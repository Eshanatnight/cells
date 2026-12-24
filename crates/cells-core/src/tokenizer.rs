//! Splitting a file into records and cells.
//!
//! Deliberately more permissive than RFC 4180: one cell may mix quoted and bare
//! runs, which is how uProf writes headers such as `"CPU_TIME" (seconds)`.

/// A single parsed cell.
///
/// `offset`/`length` span the unescaped value in [`TokenizedCsv::values`];
/// `source_offset`/`source_length` span the bytes it was written as in the
/// file, quotes included. Both are needed: the value is what the reader sees,
/// and the source is what a save copies through untouched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Field {
    pub offset: u32,
    pub length: u32,
    pub source_offset: u32,
    pub source_length: u32,
    pub quoted: bool,
}

/// One record.
///
/// A record covers more than one physical line only when a quoted cell contains
/// a newline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowSpan {
    pub first_field: u32,
    pub field_count: u32,
    /// 1-based physical line the record starts on.
    pub line: u32,
}

impl Default for RowSpan {
    fn default() -> Self {
        Self { first_field: 0, field_count: 0, line: 1 }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenizedCsv {
    /// Unescaped cell text; `Field` offsets point here.
    pub values: String,
    pub fields: Vec<Field>,
    pub rows: Vec<RowSpan>,
}

/// The largest file `cells` will hold.
///
/// Past this much text the 32-bit offsets in [`Field`] stop addressing it and
/// the grid goes quietly wrong, so the ceiling is not a preference: it is where
/// the representation runs out, less a margin. The offsets fail at
/// `u32::MAX`, one byte short of 4 GiB; the margin below that is what the
/// unescaped buffer is allowed to cost over the source it came from.
pub const MAX_DOCUMENT_BYTES: usize = (4 << 30) - (1 << 27);

/// Narrows a buffer position to the 32 bits [`Field`] stores it in.
///
/// Keeps [`Field`] at 20 bytes rather than the 40 `usize` would cost. The load
/// path bounds the file at [`MAX_DOCUMENT_BYTES`] long before the tokenizer
/// sees it, so the saturating arm is unreachable.
fn narrow(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Splits `source` into records and cells.
///
/// Quotes are unescaped into [`TokenizedCsv::values`]. The source is left alone
/// so that saving can copy the bytes of every cell the reader did not touch.
pub fn tokenize(source: &[u8], delimiter: u8) -> TokenizedCsv {
    let size = source.len();
    if size == 0 {
        return TokenizedCsv::default();
    }

    // Unescaping only ever drops bytes, so the source length covers the whole
    // file in one allocation. Repairing invalid UTF-8 can grow a cell, which is
    // the one case this has to be resized for, and it does not happen at all in
    // a well-formed file.
    let mut values = String::with_capacity(size);
    let mut fields: Vec<Field> = Vec::new();
    let mut rows: Vec<RowSpan> = Vec::new();
    // Reused across every cell in the file, so the cost is one allocation.
    let mut cell: Vec<u8> = Vec::new();

    let mut read = 0usize;
    let mut line = 1u32;
    let mut more = true;

    while more {
        let first_field = narrow(fields.len());
        let row_line = line;
        let mut row_done = false;

        while !row_done {
            let offset = narrow(values.len());
            let source_start = read;
            // Where the cell ends in the source, taken before the delimiter or
            // the line terminator is consumed so neither counts as part of it.
            let mut source_end = read;
            let mut in_quotes = false;
            let mut quoted = false;
            let mut field_done = false;
            cell.clear();

            while !field_done {
                let Some(&byte) = source.get(read) else {
                    source_end = read;
                    row_done = true;
                    more = false;
                    break;
                };

                if in_quotes {
                    if byte == b'"' {
                        if source.get(read + 1) == Some(&b'"') {
                            cell.push(b'"');
                            read += 2;
                        } else {
                            in_quotes = false;
                            read += 1;
                        }
                    } else {
                        if byte == b'\n' {
                            line += 1;
                        }
                        cell.push(byte);
                        read += 1;
                    }
                    continue;
                }

                if byte == b'"' {
                    in_quotes = true;
                    quoted = true;
                    read += 1;
                } else if byte == delimiter {
                    source_end = read;
                    read += 1;
                    field_done = true;
                } else if byte == b'\r' {
                    source_end = read;
                    read += 1;
                    if source.get(read) == Some(&b'\n') {
                        read += 1;
                    }
                    line += 1;
                    field_done = true;
                    row_done = true;
                } else if byte == b'\n' {
                    source_end = read;
                    read += 1;
                    line += 1;
                    field_done = true;
                    row_done = true;
                } else {
                    cell.push(byte);
                    read += 1;
                }
            }

            // A quote is ASCII and so can never fall inside a multi-byte
            // sequence, which means repairing each cell as it closes gives the
            // same text as repairing the whole unescaped stream at once — and
            // keeps `offset` a byte index into `values` rather than into some
            // pre-repair buffer that no longer exists.
            values.push_str(&String::from_utf8_lossy(&cell));

            fields.push(Field {
                offset,
                length: narrow(values.len()).saturating_sub(offset),
                source_offset: narrow(source_start),
                source_length: narrow(source_end.saturating_sub(source_start)),
                quoted,
            });
        }

        rows.push(RowSpan {
            first_field,
            field_count: narrow(fields.len()).saturating_sub(first_field),
            line: row_line,
        });

        if read >= size {
            more = false;
        }
    }

    TokenizedCsv { values, fields, rows }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field_value(csv: &TokenizedCsv, field: Field) -> &str {
        let start = field.offset as usize;
        let end = start + field.length as usize;
        &csv.values[start..end]
    }

    fn field_source(source: &[u8], field: Field) -> &[u8] {
        let start = field.source_offset as usize;
        let end = start + field.source_length as usize;
        &source[start..end]
    }

    fn row_values(csv: &TokenizedCsv, row: usize) -> Vec<&str> {
        let span = csv.rows[row];
        let first = span.first_field as usize;
        let count = span.field_count as usize;
        csv.fields[first..first + count]
            .iter()
            .map(|&field| field_value(csv, field))
            .collect()
    }

    #[test]
    fn empty_input_produces_empty_result() {
        let csv = tokenize(b"", b',');
        assert_eq!(csv.values, "");
        assert_eq!(csv.fields, []);
        assert_eq!(csv.rows, []);
    }

    #[test]
    fn splits_basic_rows_and_tracks_line_numbers() {
        let source = b"a,b,c\n1,2,3\n";
        let csv = tokenize(source, b',');

        assert_eq!(csv.rows.len(), 2);
        assert_eq!(row_values(&csv, 0), vec!["a", "b", "c"]);
        assert_eq!(row_values(&csv, 1), vec!["1", "2", "3"]);
        assert_eq!(csv.rows[0].line, 1);
        assert_eq!(csv.rows[1].line, 2);
        assert!(csv.fields.iter().all(|field| !field.quoted));
    }

    #[test]
    fn handles_crlf_bare_cr_and_no_trailing_newline() {
        let source = b"x,y\r\n1,2\r3,4";
        let csv = tokenize(source, b',');

        assert_eq!(csv.rows.len(), 3);
        assert_eq!(row_values(&csv, 0), vec!["x", "y"]);
        assert_eq!(row_values(&csv, 1), vec!["1", "2"]);
        assert_eq!(row_values(&csv, 2), vec!["3", "4"]);
        assert_eq!(csv.rows[0].line, 1);
        assert_eq!(csv.rows[1].line, 2);
        assert_eq!(csv.rows[2].line, 3);
    }

    #[test]
    fn supports_custom_delimiters() {
        let source = b"k\tv\nalpha\t1,000\n";
        let csv = tokenize(source, b'\t');

        assert_eq!(csv.rows.len(), 2);
        assert_eq!(row_values(&csv, 0), vec!["k", "v"]);
        assert_eq!(row_values(&csv, 1), vec!["alpha", "1,000"]);
    }

    #[test]
    fn unescapes_quotes_embedded_delimiters_and_multiline_cells() {
        let source = b"\"a,b\",\"say \"\"hi\"\"\",\"line1\nline2\"\nnext,row,here\n";
        let csv = tokenize(source, b',');

        assert_eq!(csv.rows.len(), 2);
        assert_eq!(row_values(&csv, 0), vec!["a,b", "say \"hi\"", "line1\nline2"]);
        assert_eq!(row_values(&csv, 1), vec!["next", "row", "here"]);

        // Row 0 started on line 1 and spanned line 2 via the quoted newline, so
        // row 1 starts on physical line 3.
        assert_eq!(csv.rows[0].line, 1);
        assert_eq!(csv.rows[1].line, 3);

        // Source spans preserve original quotes verbatim for untouched saves.
        assert_eq!(field_source(source, csv.fields[0]), b"\"a,b\"");
        assert_eq!(field_source(source, csv.fields[1]), b"\"say \"\"hi\"\"\"");
        assert_eq!(field_source(source, csv.fields[2]), b"\"line1\nline2\"");
        assert!(csv.fields[0].quoted);
        assert!(csv.fields[1].quoted);
        assert!(csv.fields[2].quoted);
        assert!(!csv.fields[3].quoted);
    }

    #[test]
    fn allows_mixed_quoted_and_bare_runs_in_one_cell() {
        let source = b"\"CPU_TIME\" (seconds),bare\n";
        let csv = tokenize(source, b',');

        assert_eq!(row_values(&csv, 0), vec!["CPU_TIME (seconds)", "bare"]);
        assert!(csv.fields[0].quoted);
        assert_eq!(field_source(source, csv.fields[0]), b"\"CPU_TIME\" (seconds)");
    }

    #[test]
    fn handles_empty_fields_and_blank_lines() {
        let source = b",a,,\n\nb,\n";
        let csv = tokenize(source, b',');

        assert_eq!(csv.rows.len(), 3);
        assert_eq!(row_values(&csv, 0), vec!["", "a", "", ""]);
        assert_eq!(row_values(&csv, 1), vec![""]);
        assert_eq!(row_values(&csv, 2), vec!["b", ""]);
    }

    #[test]
    fn handles_unclosed_quote_at_eof() {
        let source = b"ok,\"unclosed,tail";
        let csv = tokenize(source, b',');

        assert_eq!(csv.rows.len(), 1);
        assert_eq!(row_values(&csv, 0), vec!["ok", "unclosed,tail"]);
        assert!(csv.fields[1].quoted);
        assert_eq!(field_source(source, csv.fields[1]), b"\"unclosed,tail");
    }

    #[test]
    fn repairs_invalid_utf8_without_corrupting_offsets() {
        let source: &[u8] = &[b'o', b'k', b',', 0xFF, 0xFE, b',', b'e', b'n', b'd'];
        let csv = tokenize(source, b',');

        assert_eq!(csv.rows.len(), 1);
        assert_eq!(field_value(&csv, csv.fields[0]), "ok");
        assert_eq!(field_value(&csv, csv.fields[1]), "\u{FFFD}\u{FFFD}");
        assert_eq!(field_value(&csv, csv.fields[2]), "end");
        assert_eq!(field_source(source, csv.fields[1]), &[0xFF, 0xFE]);
        assert_eq!(field_source(source, csv.fields[2]), b"end");
    }
}
