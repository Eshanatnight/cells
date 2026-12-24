//! Reads a Parquet file as the sheet it would have been, and writes one back.
//!
//! Everything else — the grid, the sections, the heatmap, the totals, insert
//! mode, undo — then works on it without knowing where it came from. What
//! cannot survive the trip through text is refused rather than approximated: a
//! type with no text form is caught in the file's footer before a page is
//! decoded, and a null in a string column is refused because a null and an
//! empty string are the same cell once written out. A list of values is held,
//! because `[1,2]` is exactly those two numbers — but a null inside one is the
//! same text as an empty element, so that is refused too, off the decoded column
//! because the footer counts a list's nulls and its elements' as one number.
//!
//! Nothing else is materialised. Opening a file measures how wide each column
//! draws and what range each covers, and stops; the cells themselves arrive a
//! window at a time as the reader scrolls to them, and a save streams the
//! source file back out with the typed cells put in as they pass. Turning the
//! whole table into CSV and tokenizing it straight back cost forty-three
//! seconds and five point eight gigabytes on a ninety megabyte file, of which
//! reading Parquet was about four percent.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufWriter, Read as _, Write as _};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use arrow_array::builder::{
    BooleanBuilder, Float32Builder, Float64Builder, PrimitiveBuilder, StringBuilder,
};
use arrow_array::types::{
    Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type,
    UInt64Type,
};
use arrow_array::{
    Array, ArrowPrimitiveType, BooleanArray, Float32Array, Float64Array,
    GenericListArray, LargeStringArray, OffsetSizeTrait, PrimitiveArray, RecordBatch,
    StringArray,
};
use arrow_buffer::{NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, FieldRef, Schema};
use cells_core::document::{
    Cells, ColumnCells, ColumnText, Document, RowWindow, write_file_bytes,
};
use cells_core::dump::dump_row_line;
use cells_core::edit::{Edits, quote_field, splice_cells};
use cells_core::model::{Model, RowSections, load_model};
use cells_core::schema::{
    ColumnSchema, ColumnType, Compression, LIST_CLOSE, LIST_OPEN, LIST_SEPARATOR, Shape,
    TableSchema, double_width, fits_column, float_width, format_double, format_float,
    list_elements, narrowest_column_type, parse_boolean, parse_double_cell, parse_integer,
};
use cells_core::section::{ColumnInfo, Section, SectionKind, SectionRows};
use cells_core::types::{
    CellAddress, CellType, column_label, contains_fold, display_width, format_address,
    parse_number, trim_ascii,
};
use cells_core::view::{CellRange, Running, Totals};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{
    ArrowReaderOptions, ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder,
};
use parquet::basic::{Compression as ParquetCompression, ZstdLevel};
use parquet::file::metadata::PageIndexPolicy;
use parquet::file::properties::WriterProperties;

const MAGIC: &[u8; 4] = b"PAR1";

/// A Parquet sheet's text is generated here rather than read from a file, so
/// the delimiter is ours to pick and there is nothing to be gained by picking
/// anything but the one a reader would expect.
const DELIMITER: u8 = b',';

/// Which writer a save uses is decided by what the file is called.
///
/// A file being created has nothing else to say what it ought to be. Reading
/// goes by the magic instead, because an existing file can say for itself.
pub fn names_parquet(path: &str) -> bool {
    matches!(
        std::path::Path::new(path).extension().and_then(std::ffi::OsStr::to_str),
        Some("parquet" | "pq")
    )
}

/// Whether those bytes open with the Parquet magic.
///
/// Read from the file rather than guessed from its name, because what a file is
/// called is not what it is.
pub fn looks_like_parquet(path: &str) -> bool {
    let mut head = [0u8; MAGIC.len()];
    File::open(path).and_then(|mut file| file.read_exact(&mut head)).is_ok()
        && &head == MAGIC
}

/// The bytes on disk after a write, for the message that reports what was
/// written.
pub fn file_byte_size(path: &str) -> Option<usize> {
    usize::try_from(fs::metadata(path).ok()?.len()).ok()
}

/// A Parquet sheet, and the types it arrived with.
///
/// A CSV sheet comes back without a schema, which is what tells the writer it
/// has one to infer.
#[derive(Debug, Clone)]
pub struct SheetLoad {
    pub model: Model,
    pub schema: Option<TableSchema>,
}

/// What Parquet's LIST logical type calls the field its elements are held in.
///
/// Written rather than read: a file that names it something else is read by
/// what its elements are, not by what the field around them is called.
const LIST_ELEMENT: &str = "element";

const fn column_type_of(data_type: &DataType) -> Option<ColumnType> {
    match data_type {
        DataType::Boolean => Some(ColumnType::Bool),
        DataType::Int8 => Some(ColumnType::Int8),
        DataType::Int16 => Some(ColumnType::Int16),
        DataType::Int32 => Some(ColumnType::Int32),
        DataType::Int64 => Some(ColumnType::Int64),
        DataType::UInt8 => Some(ColumnType::UInt8),
        DataType::UInt16 => Some(ColumnType::UInt16),
        DataType::UInt32 => Some(ColumnType::UInt32),
        DataType::UInt64 => Some(ColumnType::UInt64),
        DataType::Float32 => Some(ColumnType::Float),
        DataType::Float64 => Some(ColumnType::Double),
        DataType::Utf8 | DataType::LargeUtf8 => Some(ColumnType::String),
        _ => None,
    }
}

/// What a column of one of those values is, shape and all.
///
/// A list of a type text can carry is one too, because `[1,2]` is those two
/// numbers and nothing else. A list of strings is not: a comma inside an element
/// would need a quoting rule invented for the inside of a cell, and inventing
/// one is the approximation everything here exists to refuse. Nor is a list of
/// lists, whose elements are not values at all.
fn column_schema_of(data_type: &DataType) -> Option<ColumnSchema> {
    match data_type {
        DataType::List(element) => list_schema_of(element, false),
        DataType::LargeList(element) => list_schema_of(element, true),
        values => column_type_of(values).map(ColumnSchema::one),
    }
}

fn list_schema_of(element: &FieldRef, large: bool) -> Option<ColumnSchema> {
    let values = column_type_of(element.data_type())?;
    (values != ColumnType::String).then_some(ColumnSchema::list(values, large))
}

const fn arrow_values_type(values: ColumnType) -> DataType {
    match values {
        ColumnType::Bool => DataType::Boolean,
        ColumnType::Int8 => DataType::Int8,
        ColumnType::Int16 => DataType::Int16,
        ColumnType::Int32 => DataType::Int32,
        ColumnType::Int64 => DataType::Int64,
        ColumnType::UInt8 => DataType::UInt8,
        ColumnType::UInt16 => DataType::UInt16,
        ColumnType::UInt32 => DataType::UInt32,
        ColumnType::UInt64 => DataType::UInt64,
        ColumnType::Float => DataType::Float32,
        ColumnType::Double => DataType::Float64,
        ColumnType::String => DataType::Utf8,
    }
}

/// The Arrow type a column is written back as.
///
/// A list's elements are nullable and named the way Parquet's LIST type names
/// them, whatever they were called in the file this came from. Nothing reads
/// that name back — [`column_schema_of`] goes by the element type — and
/// `RecordBatch` compares nested types without it, so a file that called it
/// something else still streams through untouched.
fn arrow_type_of(column: ColumnSchema) -> DataType {
    let values = arrow_values_type(column.values);
    match column.shape {
        Shape::One => values,
        Shape::List { large } => {
            let element = Arc::new(Field::new(LIST_ELEMENT, values, true));
            if large { DataType::LargeList(element) } else { DataType::List(element) }
        }
    }
}

/// The types every column holds, and the names they came with.
///
/// Checked against the Arrow schema rather than the Parquet one because that is
/// where a decimal, a timestamp, a list and a struct all show up as themselves.
fn read_schema(schema: &Schema) -> Result<(TableSchema, Vec<String>)> {
    let mut columns = Vec::with_capacity(schema.fields().len());
    let mut names = Vec::with_capacity(schema.fields().len());
    for field in schema.fields() {
        let Some(column) = column_schema_of(field.data_type()) else {
            bail!(
                "column {} is {}, which cells cannot hold without changing it",
                field.name(),
                field.data_type()
            );
        };
        columns.push(column);
        names.push(field.name().clone());
    }
    if columns.is_empty() {
        bail!("the file has no columns");
    }
    Ok((TableSchema { columns }, names))
}

fn string_null_message(name: &str) -> String {
    format!(
        "column {name} holds nulls, and a null is indistinguishable from an empty \
         string once the column is text"
    )
}

fn element_null_message(name: &str) -> String {
    format!(
        "column {name} holds a null inside a list, and a null element is \
         indistinguishable from an empty one once the list is text"
    )
}

/// Whether a string column holds what a text cell cannot say apart.
///
/// A list column's own nulls are no trouble — the empty cell is the null list
/// and `[]` is the empty one — so only the values inside it are asked about.
const fn holds_ambiguous_nulls(column: ColumnSchema) -> bool {
    matches!(column.shape, Shape::One) && matches!(column.values, ColumnType::String)
}

/// A null and an empty string are the same empty cell once written as text.
///
/// So a string column that holds one cannot be read back as what it was.
/// Numbers and booleans have no such trouble: empty is never one of their
/// values, so there the empty cell means null and nothing else.
///
/// Statistics are optional in the format, so this only refuses what the footer
/// admits to. Whatever it does not is caught after decoding, where the count is
/// no longer a matter of trust.
///
/// The chunks are the file's leaf columns and these are its Arrow fields, which
/// line up one for one because every type cells accepts is one leaf: a list of
/// values included, since what is repeated is the leaf itself.
fn stated_string_nulls(
    metadata: &parquet::file::metadata::ParquetMetaData,
    schema: &TableSchema,
    names: &[String],
) -> Option<String> {
    for group in metadata.row_groups() {
        for (index, chunk) in group.columns().iter().enumerate() {
            if !schema.columns.get(index).copied().is_some_and(holds_ambiguous_nulls) {
                continue;
            }
            let nulls = chunk.statistics().and_then(parquet::file::statistics::Statistics::null_count_opt);
            if nulls.is_some_and(|count| count > 0) {
                let name = names.get(index).map_or("?", String::as_str);
                return Some(string_null_message(name));
            }
        }
    }
    None
}

/// Narrows a position in a column's text to the 32 bits an offset holds.
///
/// A column's text only ever covers one window, which is a few hundred rows, so
/// the saturating arm is unreachable — and saturating there would collapse a
/// cell to empty rather than address the wrong bytes.
fn narrow(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Appends every value of a primitive column, one arm for the whole column.
///
/// The array's type is resolved once here rather than rediscovered at each
/// cell. Asking `as_any().downcast_ref()` in turn for fourteen array types at
/// every one of a hundred and seventy million cells was a seventh of the old
/// load on its own.
fn write_primitive<T>(array: &dyn Array, into: &mut ColumnText) -> bool
where
    T: ArrowPrimitiveType,
    T::Native: std::fmt::Display,
{
    let Some(values) = array.as_any().downcast_ref::<PrimitiveArray<T>>() else {
        return false;
    };
    for value in values {
        if let Some(value) = value {
            let _ = write!(into.text, "{value}");
        }
        into.offsets.push(narrow(into.text.len()));
    }
    true
}

/// The same, for the two float widths, which spell themselves shortest-round-
/// trip so a column nobody touched reads back as itself.
fn write_floats(array: &dyn Array, into: &mut ColumnText, double: bool) -> bool {
    if double {
        let Some(values) = array.as_any().downcast_ref::<Float64Array>() else {
            return false;
        };
        for value in values {
            if let Some(value) = value {
                into.text.push_str(&format_double(value));
            }
            into.offsets.push(narrow(into.text.len()));
        }
        return true;
    }
    let Some(values) = array.as_any().downcast_ref::<Float32Array>() else {
        return false;
    };
    for value in values {
        if let Some(value) = value {
            into.text.push_str(&format_float(value));
        }
        into.offsets.push(narrow(into.text.len()));
    }
    true
}

fn write_booleans(array: &dyn Array, into: &mut ColumnText) -> bool {
    let Some(values) = array.as_any().downcast_ref::<BooleanArray>() else {
        return false;
    };
    for value in values {
        if let Some(value) = value {
            into.text.push_str(if value { "true" } else { "false" });
        }
        into.offsets.push(narrow(into.text.len()));
    }
    true
}

/// Stored as the file holds it, quotes and delimiters and all.
///
/// Quoting is what a CSV *write* does, not what a cell contains: the old path
/// spelled the sheet out as CSV and tokenized it straight back, so the quotes
/// it added were taken off again before anything saw them. Adding them here and
/// leaving them on would put them on screen.
///
/// A large string is a separate array type rather than a wider flavour of the
/// same one, so it needs asking for by name. Without that arm it downcasts to
/// nothing and every value in the column reads as empty.
fn write_strings(array: &dyn Array, into: &mut ColumnText) -> bool {
    if let Some(values) = array.as_any().downcast_ref::<StringArray>() {
        for value in values {
            into.text.push_str(value.unwrap_or_default());
            into.offsets.push(narrow(into.text.len()));
        }
        return true;
    }
    let Some(values) = array.as_any().downcast_ref::<LargeStringArray>() else {
        return false;
    };
    for value in values {
        into.text.push_str(value.unwrap_or_default());
        into.offsets.push(narrow(into.text.len()));
    }
    true
}

/// A list column as `[1,2]`, one cell a row, with the empty cell for the null
/// list and `[]` for the empty one.
///
/// The elements are spelled by the same code that spells a column of them, once
/// for the whole batch, so a list of a type reads exactly as a column of it
/// would. Then each row is the run of that text its offsets name, which is the
/// only place the brackets and the separator are written.
fn write_lists<O: OffsetSizeTrait>(
    array: &dyn Array,
    values: ColumnType,
    into: &mut ColumnText,
) -> bool {
    let Some(lists) = array.as_any().downcast_ref::<GenericListArray<O>>() else {
        return false;
    };
    let elements = column_text_of(lists.values().as_ref(), ColumnSchema::one(values));
    for (row, bounds) in lists.value_offsets().windows(2).enumerate() {
        // A null row writes nothing at all, which is the empty cell every other
        // null is. An empty list writes the brackets and so keeps them apart.
        let run = match *bounds {
            [first, last] if lists.is_valid(row) => {
                Some(first.as_usize()..last.as_usize())
            }
            _ => None,
        };
        if let Some(run) = run {
            into.text.push(LIST_OPEN);
            for (written, index) in run.enumerate() {
                if written > 0 {
                    into.text.push(LIST_SEPARATOR);
                }
                into.text.push_str(elements.value(index));
            }
            into.text.push(LIST_CLOSE);
        }
        into.offsets.push(narrow(into.text.len()));
    }
    true
}

/// One column of a batch as the text the grid shows, appended to what is
/// already there.
///
/// A column whose array is not the type its schema claims leaves empty cells
/// rather than wrong ones, though `read_schema` has already ruled that out.
fn write_column(array: &dyn Array, column: ColumnSchema, into: &mut ColumnText) {
    let written = match column.shape {
        Shape::List { large: false } => write_lists::<i32>(array, column.values, into),
        Shape::List { large: true } => write_lists::<i64>(array, column.values, into),
        Shape::One => match column.values {
            ColumnType::Bool => write_booleans(array, into),
            ColumnType::Int8 => write_primitive::<Int8Type>(array, into),
            ColumnType::Int16 => write_primitive::<Int16Type>(array, into),
            ColumnType::Int32 => write_primitive::<Int32Type>(array, into),
            ColumnType::Int64 => write_primitive::<Int64Type>(array, into),
            ColumnType::UInt8 => write_primitive::<UInt8Type>(array, into),
            ColumnType::UInt16 => write_primitive::<UInt16Type>(array, into),
            ColumnType::UInt32 => write_primitive::<UInt32Type>(array, into),
            ColumnType::UInt64 => write_primitive::<UInt64Type>(array, into),
            ColumnType::Float => write_floats(array, into, false),
            ColumnType::Double => write_floats(array, into, true),
            ColumnType::String => write_strings(array, into),
        },
    };
    if !written {
        for _ in 0..array.len() {
            into.offsets.push(narrow(into.text.len()));
        }
    }
}

/// One column of a batch on its own, for the places that want a single column
/// rather than a whole window.
fn column_text_of(array: &dyn Array, column: ColumnSchema) -> ColumnText {
    let mut text = ColumnText { text: String::new(), offsets: vec![0] };
    write_column(array, column, &mut text);
    text
}

/// Whether any element inside those lists is null.
///
/// Only the elements this batch's rows reach are asked about: the child array a
/// list holds is the whole of it, and a sliced batch would otherwise be refused
/// for a null no row of it can see.
fn null_elements<O: OffsetSizeTrait>(array: &dyn Array) -> bool {
    let Some(lists) = array.as_any().downcast_ref::<GenericListArray<O>>() else {
        return false;
    };
    let offsets = lists.value_offsets();
    let (Some(first), Some(last)) = (offsets.first(), offsets.last()) else {
        return false;
    };
    let (start, end) = (first.as_usize(), last.as_usize());
    end > start && lists.values().slice(start, end - start).null_count() > 0
}

/// The nulls a decoded batch holds that its text could not tell from an empty
/// cell, which the footer may not have admitted to.
///
/// A file whose writer left the statistics out gets the same answer as one that
/// did not, only later. Nothing in the footer answers it for a list at all: the
/// nulls it counts there are the column's own and its elements' together, and it
/// is only the elements' that are a problem.
fn decoded_nulls(
    batch: &RecordBatch,
    schema: &TableSchema,
    names: &[String],
) -> Option<String> {
    schema.columns.iter().enumerate().find_map(|(index, &column)| {
        let array = batch.columns().get(index)?.as_ref();
        let name = || names.get(index).map_or("?", String::as_str);
        match column.shape {
            Shape::One => (holds_ambiguous_nulls(column) && array.null_count() > 0)
                .then(|| string_null_message(name())),
            Shape::List { large: false } => {
                null_elements::<i32>(array).then(|| element_null_message(name()))
            }
            Shape::List { large: true } => {
                null_elements::<i64>(array).then(|| element_null_message(name()))
            }
        }
    })
}

/// What one column comes to: how wide its text draws, and the range its numbers
/// cover for the heatmap to scale against.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ColumnMeasure {
    width: usize,
    min: Option<f64>,
    max: Option<f64>,
    /// Whether any row of the column holds anything at all.
    any_value: bool,
}

impl ColumnMeasure {
    fn widened(self, width: usize) -> Self {
        Self { width: self.width.max(width), ..self }
    }

    /// Values that are not numbers are left out of the range: `parse_number`
    /// refuses them too, so a column holding one `inf` keeps a scale the rest
    /// of it can be read against.
    fn covering(self, value: f64) -> Self {
        if !value.is_finite() {
            return self;
        }
        Self {
            min: Some(self.min.map_or(value, |seen: f64| seen.min(value))),
            max: Some(self.max.map_or(value, |seen: f64| seen.max(value))),
            ..self
        }
    }

    fn merged(self, other: Self) -> Self {
        let pick = |left: Option<f64>, right: Option<f64>, take: fn(f64, f64) -> f64| {
            match (left, right) {
                (Some(left), Some(right)) => Some(take(left, right)),
                (left, right) => left.or(right),
            }
        };
        Self {
            width: self.width.max(other.width),
            min: pick(self.min, other.min, f64::min),
            max: pick(self.max, other.max, f64::max),
            any_value: self.any_value || other.any_value,
        }
    }
}

/// The widest an integer column spells, and the range it covers, from two
/// formatted values rather than twelve million.
///
/// Exact: an integer's text length is monotonic in its magnitude, so whichever
/// end of the range is longer is the widest the column draws.
fn measure_integers<T>(array: &dyn Array) -> Option<ColumnMeasure>
where
    T: ArrowPrimitiveType,
    T::Native: PartialOrd + std::fmt::Display,
{
    let values = array.as_any().downcast_ref::<PrimitiveArray<T>>()?;
    let mut low: Option<T::Native> = None;
    let mut high: Option<T::Native> = None;
    for value in values.iter().flatten() {
        low = Some(low.map_or(value, |seen| if value < seen { value } else { seen }));
        high = Some(high.map_or(value, |seen| if value > seen { value } else { seen }));
    }
    let start = ColumnMeasure { any_value: low.is_some(), ..ColumnMeasure::default() };
    Some([low, high].into_iter().flatten().fold(start, |measure, bound| {
        // Read back out of the text, the way the grid reads it: a `UINT64` past
        // what an f64 spells exactly rounds here exactly as `parse_number`
        // would, so the heat scale is the one the cells imply.
        let text = bound.to_string();
        let wider = measure.widened(display_width(&text));
        parse_number(&text).map_or(wider, |value| wider.covering(value))
    }))
}

/// The two float widths have to be formatted one value at a time.
///
/// A float's shortest round trip is not monotonic in its value — `0.1` is three
/// characters and `0.30000000000000004` is nineteen — so no pair of bounds
/// answers for the column and there is nothing to do but spell every one.
fn measure_doubles(array: &dyn Array) -> Option<ColumnMeasure> {
    let values = array.as_any().downcast_ref::<Float64Array>()?;
    let start = ColumnMeasure {
        any_value: values.null_count() < values.len(),
        ..ColumnMeasure::default()
    };
    // One buffer for the column rather than three `String`s a value: this loop
    // runs sixty-four million times on a large file and was most of what
    // opening one cost.
    let mut scratch = String::new();
    Some(values.iter().flatten().fold(start, |measure, value| {
        measure.widened(double_width(value, &mut scratch)).covering(value)
    }))
}

fn measure_singles(array: &dyn Array) -> Option<ColumnMeasure> {
    let values = array.as_any().downcast_ref::<Float32Array>()?;
    let start = ColumnMeasure {
        any_value: values.null_count() < values.len(),
        ..ColumnMeasure::default()
    };
    let mut scratch = String::new();
    Some(values.iter().flatten().fold(start, |measure, value| {
        measure.widened(float_width(value, &mut scratch)).covering(f64::from(value))
    }))
}

fn measure_booleans(array: &dyn Array) -> Option<ColumnMeasure> {
    let values = array.as_any().downcast_ref::<BooleanArray>()?;
    Some(values.iter().flatten().fold(ColumnMeasure::default(), |measure, value| {
        let measure = measure.widened(if value { 4 } else { 5 });
        ColumnMeasure { any_value: true, ..measure }
    }))
}

fn measure_strings(array: &dyn Array) -> Option<ColumnMeasure> {
    let fold = |measure: ColumnMeasure, value: &str| {
        let measure = measure.widened(display_width(value));
        ColumnMeasure { any_value: measure.any_value || !value.is_empty(), ..measure }
    };
    if let Some(values) = array.as_any().downcast_ref::<StringArray>() {
        return Some(values.iter().flatten().fold(ColumnMeasure::default(), fold));
    }
    let values = array.as_any().downcast_ref::<LargeStringArray>()?;
    Some(values.iter().flatten().fold(ColumnMeasure::default(), fold))
}

/// A list column is measured off its own text, which is the one column type that
/// has to be spelled to be measured.
///
/// How wide a row draws is the sum of its elements and the punctuation between
/// them, so no pair of bounds answers for the column the way an integer's ends
/// answer for a column of them. Spelling it is also what makes the width exactly
/// what the grid draws, since it is the same text the grid will be handed.
///
/// A list holds no number the heatmap could scale against, so it covers no
/// range: `[1,2]` is one cell and not two, and averaging what is inside it would
/// be a number the sheet does not contain.
fn measure_lists(array: &dyn Array, column: ColumnSchema) -> ColumnMeasure {
    let text = column_text_of(array, column);
    (0..text.row_count()).fold(ColumnMeasure::default(), |measure, row| {
        let value = text.value(row);
        ColumnMeasure {
            any_value: measure.any_value || !value.is_empty(),
            ..measure.widened(display_width(value))
        }
    })
}

fn measure_column(array: &dyn Array, column: ColumnSchema) -> ColumnMeasure {
    let Shape::One = column.shape else {
        return measure_lists(array, column);
    };
    let measured = match column.values {
        ColumnType::Bool => measure_booleans(array),
        ColumnType::Int8 => measure_integers::<Int8Type>(array),
        ColumnType::Int16 => measure_integers::<Int16Type>(array),
        ColumnType::Int32 => measure_integers::<Int32Type>(array),
        ColumnType::Int64 => measure_integers::<Int64Type>(array),
        ColumnType::UInt8 => measure_integers::<UInt8Type>(array),
        ColumnType::UInt16 => measure_integers::<UInt16Type>(array),
        ColumnType::UInt32 => measure_integers::<UInt32Type>(array),
        ColumnType::UInt64 => measure_integers::<UInt64Type>(array),
        ColumnType::Float => measure_singles(array),
        ColumnType::Double => measure_doubles(array),
        ColumnType::String => measure_strings(array),
    };
    measured.unwrap_or_default()
}

/// How wide every column draws and what range each covers, measured without
/// building a byte of text.
///
/// This is the one thing at open that has to look at the data, and it is why a
/// column letter still means the same thing at the top of the file and the
/// bottom. The footer cannot answer it: it knows a column's type and its
/// bounds, but not how long its values spell, and for a string column it knows
/// nothing about length at all.
///
/// A batch is measured and dropped, so the pass costs one decode and holds
/// nothing.
fn measure_columns(
    reader: ParquetRecordBatchReader,
    schema: &TableSchema,
    names: &[String],
) -> Result<Vec<ColumnMeasure>> {
    let mut measures = vec![ColumnMeasure::default(); schema.columns.len()];
    for batch in reader {
        let batch = batch?;
        // A file whose writer left the statistics out gets the same answer as
        // one that did not, only here rather than from the footer.
        if let Some(nulls) = decoded_nulls(&batch, schema, names) {
            bail!(nulls);
        }
        for (index, &column) in schema.columns.iter().enumerate() {
            let Some(array) = batch.columns().get(index) else { continue };
            let batched = measure_column(array.as_ref(), column);
            if let Some(measure) = measures.get_mut(index) {
                *measure = measure.merged(batched);
            }
        }
    }
    Ok(measures)
}

/// What the grid should call a column, decided by the file rather than by
/// reading its cells back as text.
///
/// The schema already knows: a numeric column is numeric whatever its values
/// spell. Deciding it by parsing a hundred and seventy million cells was a
/// sixth of the old load, and it got a `DOUBLE` column holding one `NaN` wrong
/// into the bargain.
/// A list is text whatever it holds: `[1,2]` is not a number, and a column of
/// them has nothing for the heatmap to shade.
const fn cell_type_of(column: ColumnSchema, any_value: bool) -> CellType {
    if !any_value {
        return CellType::Empty;
    }
    match (column.shape, column.values) {
        (Shape::List { .. }, _) | (Shape::One, ColumnType::String | ColumnType::Bool) => {
            CellType::Text
        }
        (Shape::One, _) => CellType::Number,
    }
}

/// The single table a Parquet sheet is.
///
/// `parquet_obstacle` already refuses anything that is not one, so there is
/// nothing for the block detector to find: no banners, no blank lines, no
/// stack of unrelated tables, and a header on row 0. Running the CSV
/// heuristics over twelve million rows would be a sixth of the load spent
/// rediscovering what the schema says.
fn one_table(names: &[String], schema: &TableSchema, measures: &[ColumnMeasure]) -> Section {
    let columns = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let measure = measures.get(index).copied().unwrap_or_default();
            let column = schema
                .columns
                .get(index)
                .copied()
                .unwrap_or(ColumnSchema::one(ColumnType::String));
            ColumnInfo {
                name: name.clone(),
                kind: cell_type_of(column, measure.any_value),
                content_width: display_width(name).max(measure.width).max(1),
                min_value: measure.min,
                max_value: measure.max,
            }
        })
        .collect();
    Section {
        title: String::new(),
        kind: SectionKind::Table,
        header_row: Some(0),
        rows: SectionRows::Run { start: 1, end: 1 },
        columns,
        first_row: 0,
        last_row: 0,
    }
}

/// Opens a Parquet file without turning it into anything.
///
/// The sheet that comes back holds its header, how wide each column draws, and
/// the range each covers — and no cells at all. Rows arrive a window at a time
/// as the reader scrolls to them, which is what the event loop threads through
/// its fold.
///
/// What used to happen instead was the whole table spelled out as CSV and
/// tokenized straight back: on a ninety megabyte file that was forty-three
/// seconds and five point eight gigabytes, of which reading Parquet was about
/// four percent.
pub fn open_parquet(path: &str) -> Result<SheetLoad> {
    let file = File::open(path).with_context(|| format!("cannot read {path}"))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("{path} is not readable as Parquet"))?;

    let (schema, names) =
        read_schema(builder.schema()).with_context(|| path.to_owned())?;
    let metadata = Arc::clone(builder.metadata());

    if let Some(nulls) = stated_string_nulls(&metadata, &schema, &names) {
        bail!("{path}: {nulls}");
    }

    let data_rows =
        usize::try_from(metadata.file_metadata().num_rows().max(0)).unwrap_or(0);
    let reader = builder.build().with_context(|| path.to_owned())?;
    let measures =
        measure_columns(reader, &schema, &names).with_context(|| path.to_owned())?;

    // The header is a row of the sheet, the way it was when the file arrived as
    // the CSV it would have been.
    let total_rows = data_rows.saturating_add(1);
    let column_width = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let widest = measures.get(index).map_or(0, |measure| measure.width);
            display_width(name).max(widest).max(1)
        })
        .collect();
    let section = Section {
        rows: SectionRows::Run { start: 1, end: total_rows },
        last_row: total_rows.saturating_sub(1),
        ..one_table(&names, &schema, &measures)
    };

    // The reader opens looking at the top of the file, so the first window is
    // decoded now rather than leaving the first frame blank until the event
    // loop notices.
    let window = decode_window(path, &schema, 1, WINDOW_ROWS)?;
    let doc = Document {
        cells: Cells::Columns(ColumnCells {
            header: names,
            total_rows,
            file_bytes: file_byte_size(path).unwrap_or(0),
            window,
        }),
        max_field_count: schema.columns.len(),
        delimiter: DELIMITER,
        path: path.to_owned(),
    };

    Ok(SheetLoad {
        model: Model {
            doc,
            sections: vec![section],
            column_width,
            row_section: RowSections::OneTable,
        },
        schema: Some(schema),
    })
}

/// How many rows a decoded window holds.
///
/// Several screens' worth: large enough that scrolling refills rarely, small
/// enough that a refill is a handful of pages and that what the sheet costs to
/// hold does not depend on how big the file is. A file with fewer rows than
/// this is simply resident in one window.
pub const WINDOW_ROWS: usize = 512;

/// The rows of a Parquet file from `first_row`, decoded and held column by
/// column.
///
/// `first_row` is a document row, so 1 is the file's first record; row 0 is the
/// header and never comes from here. Asking past the end gives a short window
/// rather than a failure.
///
/// The page index is loaded so that `with_offset` can skip whole pages rather
/// than decompressing a row group to reach the middle of it.
pub fn decode_window(
    path: &str,
    schema: &TableSchema,
    first_row: usize,
    rows: usize,
) -> Result<RowWindow> {
    let first_row = first_row.max(1);
    let file = File::open(path).with_context(|| format!("cannot read {path}"))?;
    let options = ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Optional);
    let reader = ParquetRecordBatchReaderBuilder::try_new_with_options(file, options)
        .with_context(|| format!("{path} is no longer readable as Parquet"))?
        .with_offset(first_row - 1)
        .with_limit(rows)
        .with_batch_size(rows.max(1))
        .build()
        .with_context(|| path.to_owned())?;

    let mut columns: Vec<ColumnText> =
        vec![ColumnText { text: String::new(), offsets: vec![0] }; schema.columns.len()];
    for batch in reader {
        let batch = batch?;
        for (index, &column) in schema.columns.iter().enumerate() {
            let Some(array) = batch.columns().get(index) else { continue };
            if let Some(text) = columns.get_mut(index) {
                write_column(array.as_ref(), column, text);
            }
        }
    }
    Ok(RowWindow { first_row, columns })
}

/// The same sheet with a different run of rows decoded into it.
///
/// The window is state, not a cache: it is replaced wholesale and the model
/// that comes back is the one the next frame draws from.
pub fn with_window(model: Model, window: RowWindow) -> Model {
    let Cells::Columns(columns) = model.doc.cells else { return model };
    Model {
        doc: Document {
            cells: Cells::Columns(ColumnCells { window, ..columns }),
            ..model.doc
        },
        ..model
    }
}

/// Parquet or CSV, decided by the file's magic.
pub fn load_any_model(path: &str, delimiter: u8) -> Result<SheetLoad> {
    if looks_like_parquet(path) {
        return open_parquet(path);
    }
    let model = load_model(path, delimiter).map_err(|reason| anyhow!(reason))?;
    Ok(SheetLoad { model, schema: None })
}

/// The rows a write reads.
///
/// [`parquet_obstacle`] has already established that the table starts at the
/// top of the file, so the header is the first row and the data is everything
/// after it.
#[derive(Debug, Clone, Copy)]
struct TableRows {
    first_data: usize,
    /// One past the end.
    last_data: usize,
    columns: usize,
}

const fn rows_of(model: &Model) -> TableRows {
    TableRows {
        first_data: 1,
        last_data: model.doc.row_count(),
        columns: model.doc.max_field_count,
    }
}

/// Absent when this model is a single fixed-schema table and so can be written
/// as Parquet; otherwise the reason it cannot, in the words a person would use.
///
/// A stack of unrelated tables is the ordinary case for the reports cells was
/// built to read, and there is no honest way to give one of those a schema.
pub fn parquet_obstacle(model: &Model, edits: &Edits) -> Option<String> {
    let doc = &model.doc;
    if doc.row_count() == 0 || doc.max_field_count == 0 {
        return Some("there is nothing in it".to_owned());
    }
    if model.sections.len() != 1 {
        return Some(format!(
            "it holds {} separate tables, and a Parquet file has room for one schema",
            model.sections.len()
        ));
    }

    // What kind of block the detector made of it is deliberately not asked.
    // Those heuristics are for telling tables apart in a stack of banners and
    // key/value pairs, and put to a single unambiguous table they misjudge the
    // small shapes. The checks below settle the same question by measurement,
    // and a file that passes them is a table whatever a heuristic would call it.
    //
    // A sheet held column by column came out of a Parquet file, so it is one
    // table of one width with no blank rows by construction and there is
    // nothing to measure. Walking twelve million rows to rediscover that is
    // exactly the kind of work this rewrite exists to stop doing.
    let width = doc.max_field_count;
    if doc.columns().is_none() {
        for row in 0..doc.row_count() {
            if doc.row_blank(row) {
                return Some(format!(
                    "line {} is blank, so the rows are not one table",
                    doc.line(row)
                ));
            }
            let fields = doc.field_count(row);
            if fields != width {
                return Some(format!(
                    "line {} has {fields} fields where the header has {width}",
                    doc.line(row)
                ));
            }
        }
    }

    // The first row names the columns, which is what every reader of a CSV
    // takes it to mean and what the grid already shows it as. Read through the
    // edits, so renaming a column is an ordinary cell edit here too.
    for column in 0..width {
        let name = trim_ascii(edits.cell(doc, 0, column));
        if name.is_empty() {
            return Some(format!("column {} has no name", column_label(column)));
        }
        if let Some(earlier) =
            (0..column).find(|&earlier| trim_ascii(edits.cell(doc, 0, earlier)) == name)
        {
            return Some(format!(
                "columns {} and {} are both named {name}",
                column_label(earlier),
                column_label(column)
            ));
        }
    }
    None
}

/// The types the document's own cells imply.
///
/// Only meaningful for a model with no obstacle, which is the only kind the
/// writer is given.
pub fn infer_schema(model: &Model, edits: &Edits) -> TableSchema {
    let rows = rows_of(model);
    let columns = (0..rows.columns)
        .map(|column| {
            let cells: Vec<&str> = (rows.first_data..rows.last_data)
                .map(|row| edits.cell(&model.doc, row, column))
                .collect();
            // A cell spelled `[1,2]` in a text file is that text and not a
            // list: what a CSV holds is words, and reading one as a list would
            // be this program deciding the file meant something it never said.
            ColumnSchema::one(narrowest_column_type(&cells))
        })
        .collect();
    TableSchema { columns }
}

/// One integer column, parsed wide and narrowed to what this width holds.
///
/// The eight widths differ in nothing but the type at the end, so they share
/// this instead of spelling the same loop eight times. A cell the width cannot
/// hold arrives here as `None` and is written as a null, which the write path
/// has already refused before reaching this point.
fn integer_column<'cell, T>(
    values: impl Iterator<Item = &'cell str>,
    capacity: usize,
) -> Arc<dyn Array>
where
    T: ArrowPrimitiveType,
    T::Native: TryFrom<i128>,
{
    let mut builder = PrimitiveBuilder::<T>::with_capacity(capacity);
    for cell in values {
        builder.append_option(
            parse_integer(trim_ascii(cell)).and_then(|value| T::Native::try_from(value).ok()),
        );
    }
    Arc::new(builder.finish())
}

/// One list column built out of the text its cells read as.
///
/// The elements of every row are gathered into one flat column and built by the
/// code that builds a column of them, so a list of a type narrows and refuses
/// exactly as a column of it does. What is left is the shape: where each row's
/// elements start, and which rows held no list at all.
fn list_from_text<'cell, O: OffsetSizeTrait>(
    cells: impl Iterator<Item = &'cell str>,
    capacity: usize,
    values: ColumnType,
) -> Result<Arc<dyn Array>> {
    let mut elements: Vec<&str> = Vec::with_capacity(capacity);
    let mut offsets: Vec<O> = Vec::with_capacity(capacity + 1);
    let mut present: Vec<bool> = Vec::with_capacity(capacity);
    offsets.push(O::usize_as(0));
    for cell in cells {
        let held = list_elements(cell);
        present.push(held.is_some());
        elements.extend(held.into_iter().flatten());
        offsets.push(O::from_usize(elements.len()).ok_or_else(|| {
            anyhow!(
                "a list column of {} elements is past what its offsets address",
                elements.len()
            )
        })?);
    }

    let child = column_from_text(elements.iter().copied(), elements.len(), values);
    let element = Arc::new(Field::new(LIST_ELEMENT, arrow_values_type(values), true));
    let any_null = present.iter().any(|&held| !held);
    let lists = GenericListArray::<O>::try_new(
        element,
        // Monotonic by construction: every offset is the length of a vector
        // that only grows.
        OffsetBuffer::new(ScalarBuffer::from(offsets)),
        child,
        any_null.then(|| NullBuffer::from(present)),
    )?;
    Ok(Arc::new(lists))
}

/// One column built out of the text its cells read as, whatever shape it holds.
///
/// Both writers come through here: the one that rebuilds a text document's
/// table, and the one that puts an edited cell back into a batch streamed off
/// the file it came from.
fn array_from_text<'cell>(
    cells: impl Iterator<Item = &'cell str>,
    capacity: usize,
    column: ColumnSchema,
) -> Result<Arc<dyn Array>> {
    match column.shape {
        Shape::One => Ok(column_from_text(cells, capacity, column.values)),
        Shape::List { large: false } => {
            list_from_text::<i32>(cells, capacity, column.values)
        }
        Shape::List { large: true } => list_from_text::<i64>(cells, capacity, column.values),
    }
}

/// One column of single values built out of the text its cells read as.
fn column_from_text<'cell>(
    values: impl Iterator<Item = &'cell str>,
    capacity: usize,
    kind: ColumnType,
) -> Arc<dyn Array> {
    match kind {
        ColumnType::Bool => {
            let mut builder = BooleanBuilder::with_capacity(capacity);
            for cell in values {
                builder.append_option(parse_boolean(trim_ascii(cell)));
            }
            Arc::new(builder.finish())
        }
        ColumnType::Int8 => integer_column::<Int8Type>(values, capacity),
        ColumnType::Int16 => integer_column::<Int16Type>(values, capacity),
        ColumnType::Int32 => integer_column::<Int32Type>(values, capacity),
        ColumnType::Int64 => integer_column::<Int64Type>(values, capacity),
        ColumnType::UInt8 => integer_column::<UInt8Type>(values, capacity),
        ColumnType::UInt16 => integer_column::<UInt16Type>(values, capacity),
        ColumnType::UInt32 => integer_column::<UInt32Type>(values, capacity),
        ColumnType::UInt64 => integer_column::<UInt64Type>(values, capacity),
        ColumnType::Float => {
            let mut builder = Float32Builder::with_capacity(capacity);
            for cell in values {
                #[allow(clippy::cast_possible_truncation, reason = "a FLOAT column is f32 by definition")]
                builder.append_option(parse_double_cell(trim_ascii(cell)).map(|v| v as f32));
            }
            Arc::new(builder.finish())
        }
        ColumnType::Double => {
            let mut builder = Float64Builder::with_capacity(capacity);
            for cell in values {
                builder.append_option(parse_double_cell(trim_ascii(cell)));
            }
            Arc::new(builder.finish())
        }
        ColumnType::String => {
            // Not trimmed and never null: what the cell holds is what the
            // column holds.
            let mut builder = StringBuilder::with_capacity(capacity, capacity * 8);
            for cell in values {
                builder.append_value(cell);
            }
            Arc::new(builder.finish())
        }
    }
}

fn build_column(
    doc: &Document,
    edits: &Edits,
    rows: TableRows,
    column: usize,
    kind: ColumnSchema,
) -> Result<Arc<dyn Array>> {
    let capacity = rows.last_data.saturating_sub(rows.first_data);
    let cells = (rows.first_data..rows.last_data).map(|row| edits.cell(doc, row, column));
    array_from_text(cells, capacity, kind)
}

fn compression_codec(compression: Compression) -> ParquetCompression {
    match compression {
        Compression::Snappy => ParquetCompression::SNAPPY,
        Compression::Zstd => ParquetCompression::ZSTD(ZstdLevel::default()),
        Compression::None => ParquetCompression::UNCOMPRESSED,
    }
}

/// Writes the model to that path, picking the writer from what the target is
/// called.
///
/// CSV is the document's own bytes with the edits spliced in, Parquet is the
/// table rebuilt from the same cells. A sheet that arrived with a schema keeps
/// it, so a DOUBLE column of whole numbers stays a DOUBLE; one that did not has
/// its types read off its own cells.
///
/// This is where a splice happens, and the only place. An edit used to rewrite
/// the file's bytes as it was typed; now the bytes are written once, here.
///
/// Both `:w` and `--convert` come through here, so converting a file means the
/// same thing whichever way it was asked for.
pub fn write_model_as(
    path: &str,
    model: &Model,
    edits: &Edits,
    schema: Option<&TableSchema>,
    compression: Compression,
) -> Result<()> {
    if !names_parquet(path) {
        // A sheet held column by column has no bytes to splice: it is the file
        // it came from plus whatever was typed, and the text is generated on
        // the way out rather than kept.
        if model.doc.columns().is_some() {
            let schema = schema.cloned().unwrap_or_else(|| infer_schema(model, edits));
            return stream_csv(path, model, edits, &schema);
        }
        let bytes = splice_cells(&model.doc, edits.as_slice());
        return write_file_bytes(path, &bytes).map_err(|reason| anyhow!(reason));
    }
    if let Some(obstacle) = parquet_obstacle(model, edits) {
        bail!("cannot write {path} as Parquet: {obstacle}");
    }
    let schema = schema.cloned().unwrap_or_else(|| infer_schema(model, edits));
    write_parquet(path, model, edits, &schema, compression)
}

/// Where a sheet's own rows come from when it holds none.
///
/// A columnar sheet is the Parquet file it was opened from, so anything that
/// wants all of it reads that file again rather than asking the document.
fn source_reader(model: &Model) -> Result<ParquetRecordBatchReader> {
    let path = &model.doc.path;
    let file = File::open(path).with_context(|| format!("cannot read {path}"))?;
    ParquetRecordBatchReaderBuilder::try_new(file)
        .and_then(ParquetRecordBatchReaderBuilder::build)
        .with_context(|| format!("{path} is no longer readable as Parquet"))
}

/// Runs `visit` over every batch of the file a columnar sheet came from,
/// telling it which document row the batch starts at.
///
/// One batch is held at a time, so a scan of twelve million rows costs a decode
/// and no memory. `visit` answers whether to carry on, so a scan that has
/// already found what it wanted stops decoding.
fn scan_source(
    model: &Model,
    mut visit: impl FnMut(&RecordBatch, usize) -> Result<bool>,
) -> Result<()> {
    let mut first_row = 1usize;
    for batch in source_reader(model)? {
        let batch = batch?;
        if !visit(&batch, first_row)? {
            return Ok(());
        }
        first_row = first_row.saturating_add(batch.num_rows());
    }
    Ok(())
}

/// A columnar sheet written out as the CSV it would have been.
///
/// Streamed straight to the file rather than built in memory: the text of a
/// ninety megabyte Parquet file is a gigabyte, and holding it is the thing this
/// rewrite removed.
fn stream_csv(
    path: &str,
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
) -> Result<()> {
    let temp = format!("{path}.cells-tmp");
    let written = write_csv_rows(&temp, model, edits, schema);
    if let Err(failure) = written {
        let _ = fs::remove_file(&temp);
        return Err(failure.context(format!("cannot write {path}")));
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        anyhow!("cannot replace {path}: {error}")
    })
}

fn write_csv_rows(
    temp: &str,
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
) -> Result<()> {
    let doc = &model.doc;
    let width = doc.max_field_count;
    let file = File::create(temp).with_context(|| format!("cannot write {temp}"))?;
    let mut out = BufWriter::new(file);

    let header: Vec<String> = (0..width)
        .map(|col| quote_field(edits.cell(doc, 0, col), DELIMITER))
        .collect();
    writeln!(out, "{}", header.join(","))?;

    let mut line = String::new();
    scan_source(model, |batch, first_row| {
        let columns = batch_text(batch, schema);
        for index in 0..batch.num_rows() {
            let row = first_row.saturating_add(index);
            line.clear();
            for col in 0..width {
                if col > 0 {
                    line.push(char::from(DELIMITER));
                }
                // Quoting happens on the way out. A cell holds what the file
                // holds; what a CSV needs to wrap in quotes to say it is the
                // CSV's business.
                let cell = overlaid(columns.get(col), edits, row, col, index);
                line.push_str(&quote_field(cell, DELIMITER));
            }
            writeln!(out, "{line}")?;
        }
        Ok(true)
    })?;
    out.flush()?;
    Ok(())
}

/// What a selected block of a windowed sheet adds up to, streamed off the file.
///
/// Ctrl-A selects every cell there is, and totalling what happened to be
/// decoded would report the window rather than the sheet. One pass, nothing
/// held, and it stops as soon as the block is behind it.
pub fn measure_range(
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
    range: &CellRange,
) -> Result<Option<Totals>> {
    let doc = &model.doc;
    let width = doc.max_field_count;
    let rows = doc.row_count();
    if width == 0 || rows == 0 {
        return Ok(None);
    }
    let last_col = range.last_col.min(width - 1);
    let last_row = range.last_row.min(rows - 1);
    if range.first_col > last_col || range.first_row > last_row {
        return Ok(None);
    }

    let mut running = Running::default();
    // The header is a row of the sheet and a block can start on it.
    if range.first_row == 0 {
        for col in range.first_col..=last_col {
            running = running.plus(edits.cell(doc, 0, col));
        }
    }
    let first_data = range.first_row.max(1);
    scan_source(model, |batch, first_row| {
        if first_row > last_row {
            return Ok(false);
        }
        let columns = batch_text(batch, schema);
        for index in 0..batch.num_rows() {
            let row = first_row.saturating_add(index);
            if row < first_data || row > last_row {
                continue;
            }
            for col in range.first_col..=last_col {
                running = running.plus(overlaid(columns.get(col), edits, row, col, index));
            }
        }
        Ok(true)
    })?;
    Ok(running.finished())
}

/// Where a search lands, gathered in one pass over the file.
///
/// Both directions and both wraps come out of the same pass, because a second
/// pass would mean a second decode and the answer to all four questions is
/// visible as the cells go by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Found {
    first: Option<CellAddress>,
    last: Option<CellAddress>,
    /// The first match at or after where a forward search begins.
    next: Option<CellAddress>,
    /// The last match at or before where a backward search begins.
    previous: Option<CellAddress>,
}

const fn noted(
    found: Found,
    at: CellAddress,
    index: usize,
    forward: usize,
    backward: Option<usize>,
) -> Found {
    Found {
        first: match found.first {
            Some(first) => Some(first),
            None => Some(at),
        },
        last: Some(at),
        next: match found.next {
            Some(next) => Some(next),
            None if index >= forward => Some(at),
            None => None,
        },
        previous: match backward {
            Some(pivot) if index <= pivot => Some(at),
            _ => found.previous,
        },
    }
}

/// The next cell holding `needle`, searched over the file rather than over what
/// is resident.
///
/// Walks the cells in the order the grid reads them and wraps at both ends, so
/// `n` and `N` land where they would on a sheet held whole.
pub fn find_in_file(
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
    needle: &str,
    from: CellAddress,
    direction: i32,
    include_current: bool,
) -> Result<Option<CellAddress>> {
    let doc = &model.doc;
    let width = doc.max_field_count;
    if width == 0 || doc.row_count() == 0 || needle.is_empty() {
        return Ok(None);
    }
    let cursor = from.row.saturating_mul(width).saturating_add(from.col.min(width - 1));
    let forward = cursor.saturating_add(usize::from(!include_current));
    let backward = if include_current { Some(cursor) } else { cursor.checked_sub(1) };

    let mut found = Found::default();
    for col in 0..width {
        if contains_fold(edits.cell(doc, 0, col), needle) {
            found = noted(found, CellAddress { col, row: 0 }, col, forward, backward);
        }
    }
    scan_source(model, |batch, first_row| {
        let columns = batch_text(batch, schema);
        for index in 0..batch.num_rows() {
            let row = first_row.saturating_add(index);
            for col in 0..width {
                let cell = overlaid(columns.get(col), edits, row, col, index);
                if contains_fold(cell, needle) {
                    let at = CellAddress { col, row };
                    found = noted(found, at, row * width + col, forward, backward);
                }
            }
        }
        Ok(true)
    })?;

    Ok(if direction >= 0 {
        found.next.or(found.first)
    } else {
        found.previous.or(found.last)
    })
}

/// Every cell of a windowed sheet, streamed out as `--dump-section` prints
/// them.
pub fn stream_section_rows(
    out: &mut impl std::io::Write,
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
    section: &Section,
) -> Result<()> {
    let width = section.column_count();
    let last = section.rows.last().unwrap_or(0);
    scan_source(model, |batch, first_row| {
        if first_row > last {
            return Ok(false);
        }
        let columns = batch_text(batch, schema);
        for index in 0..batch.num_rows() {
            let row = first_row.saturating_add(index);
            if row > last {
                break;
            }
            let cells: Vec<&str> = (0..width)
                .map(|col| overlaid(columns.get(col), edits, row, col, index))
                .collect();
            write!(out, "{}", dump_row_line(row, &cells))?;
        }
        Ok(true)
    })
}

/// Every column of a batch as the text the grid shows.
fn batch_text(batch: &RecordBatch, schema: &TableSchema) -> Vec<ColumnText> {
    schema
        .columns
        .iter()
        .enumerate()
        .map(|(index, &kind)| {
            batch
                .columns()
                .get(index)
                .map_or_else(ColumnText::default, |array| {
                    column_text_of(array.as_ref(), kind)
                })
        })
        .collect()
}

/// What a row of a streamed batch reads as: what was typed, or what the file
/// holds.
fn overlaid<'read>(
    column: Option<&'read ColumnText>,
    edits: &'read Edits,
    row: usize,
    col: usize,
    index: usize,
) -> &'read str {
    edits
        .get(row, col)
        .or_else(|| column.map(|column| column.value(index)))
        .unwrap_or_default()
}

/// Column names come from the header row, so renaming a column is an ordinary
/// edit; only the types come from the schema.
///
/// A cell that its column cannot hold stops the write and is named. Writes
/// beside the target and renames over it, so a write that fails part way
/// through cannot destroy the file it was replacing.
pub fn write_parquet(
    path: &str,
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
    compression: Compression,
) -> Result<()> {
    if let Some(obstacle) = parquet_obstacle(model, edits) {
        bail!("cannot write {path} as Parquet: {obstacle}");
    }
    let doc = &model.doc;
    let rows = rows_of(model);
    if schema.columns.len() != rows.columns {
        bail!(
            "the file has {} columns but its schema has {}",
            rows.columns,
            schema.columns.len()
        );
    }
    refuse_unfit_cells(model, edits, schema)?;

    let arrow_schema = Arc::new(Schema::new(target_fields(doc, edits, schema)));

    // Beside the target and then renamed over it, the same way a CSV write
    // does, so a write that fails part way through leaves the old file whole.
    let temp = format!("{path}.cells-tmp");
    let written = write_rows(&temp, model, edits, schema, &arrow_schema, compression);
    if let Err(failure) = written {
        let _ = fs::remove_file(&temp);
        return Err(failure.context(format!("cannot write {path}")));
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        anyhow!("cannot replace {path}: {error}")
    })
}

/// Column names come from the header row and types from the schema, so a
/// renamed column is an ordinary cell edit and nothing else moves.
///
/// Everything but a string column is nullable, because everything but a string
/// column reads the empty cell as the null. A list column is one of them: the
/// empty cell is the list that was not there, and `[]` is the one that was and
/// held nothing.
fn target_fields(doc: &Document, edits: &Edits, schema: &TableSchema) -> Vec<Field> {
    schema
        .columns
        .iter()
        .enumerate()
        .map(|(column, &kind)| {
            Field::new(
                trim_ascii(edits.cell(doc, 0, column)),
                arrow_type_of(kind),
                kind != ColumnSchema::one(ColumnType::String),
            )
        })
        .collect()
}

/// A cell its column cannot hold stops the write and is named, before anything
/// is written.
///
/// For a columnar sheet only the typed cells are checked: everything else came
/// out of that very column in the file it is being written back to, and fits by
/// construction. A text document has no such guarantee, so all of it is read.
fn refuse_unfit_cells(model: &Model, edits: &Edits, schema: &TableSchema) -> Result<()> {
    let doc = &model.doc;
    let refuse = |row: usize, column: usize, kind: ColumnSchema, cell: &str| {
        anyhow!(
            "{}: column {} is {}, and cannot hold {cell}",
            format_address(CellAddress { col: column, row }),
            trim_ascii(edits.cell(doc, 0, column)),
            kind.name()
        )
    };

    if doc.columns().is_some() {
        for edit in edits.as_slice() {
            // Row 0 names its column rather than filling it.
            let Some(&kind) = schema.columns.get(edit.col).filter(|_| edit.row > 0) else {
                continue;
            };
            if !fits_column(&edit.text, kind) {
                return Err(refuse(edit.row, edit.col, kind, &edit.text));
            }
        }
        return Ok(());
    }

    let rows = rows_of(model);
    for (column, &kind) in schema.columns.iter().enumerate() {
        for row in rows.first_data..rows.last_data {
            let cell = edits.cell(doc, row, column);
            if !fits_column(cell, kind) {
                return Err(refuse(row, column, kind, cell));
            }
        }
    }
    Ok(())
}

fn write_rows(
    temp: &str,
    model: &Model,
    edits: &Edits,
    schema: &TableSchema,
    arrow_schema: &Arc<Schema>,
    compression: Compression,
) -> Result<()> {
    let file = File::create(temp).with_context(|| format!("cannot write {temp}"))?;
    let properties =
        WriterProperties::builder().set_compression(compression_codec(compression)).build();
    let mut writer = ArrowWriter::try_new(file, Arc::clone(arrow_schema), Some(properties))?;

    if model.doc.columns().is_some() {
        // The rows come off the file the sheet was opened from, a batch at a
        // time, with the typed cells put back as they pass. Nothing larger than
        // a batch is ever held, which is what makes saving a twelve-million-row
        // sheet possible at all.
        scan_source(model, |batch, first_row| {
            let carried = carried_batch(batch, first_row, edits, schema, arrow_schema)?;
            writer.write(&carried)?;
            Ok(true)
        })?;
    } else {
        let rows = rows_of(model);
        let arrays: Vec<Arc<dyn Array>> = schema
            .columns
            .iter()
            .enumerate()
            .map(|(column, &kind)| build_column(&model.doc, edits, rows, column, kind))
            .collect::<Result<_>>()?;
        let batch = RecordBatch::try_new(Arc::clone(arrow_schema), arrays)?;
        writer.write(&batch)?;
    }

    let _ = writer.close()?;
    Ok(())
}

/// One batch of the source file on its way back out.
///
/// A column no edit touched and whose array already has the target type is
/// carried through untouched, which is the ordinary case and costs nothing. The
/// rest are rebuilt from the text their cells read as.
fn carried_batch(
    batch: &RecordBatch,
    first_row: usize,
    edits: &Edits,
    schema: &TableSchema,
    arrow_schema: &Arc<Schema>,
) -> Result<RecordBatch> {
    let last_row = first_row.saturating_add(batch.num_rows());
    let arrays: Vec<Arc<dyn Array>> = schema
        .columns
        .iter()
        .enumerate()
        .map(|(column, &kind)| {
            let wanted = arrow_type_of(kind);
            let source = batch.columns().get(column);
            let touched = edits
                .as_slice()
                .iter()
                .any(|edit| edit.col == column && (first_row..last_row).contains(&edit.row));
            // A LargeUtf8 column reads as a string but is not the type the
            // target schema names, so it is rebuilt rather than carried. The
            // question asked is the one `RecordBatch` asks of the answer, which
            // for a list looks past what the field around its elements was
            // called: a file that named it something other than `element` still
            // streams through without being spelled out and read back.
            let carried = source
                .filter(|array| !touched && array.data_type() == &wanted);
            carried.map_or_else(
                || {
                    let text = source.map_or_else(ColumnText::default, |array| {
                        column_text_of(array.as_ref(), kind)
                    });
                    let cells = (0..batch.num_rows()).map(|index| {
                        overlaid(Some(&text), edits, first_row + index, column, index)
                    });
                    array_from_text(cells, batch.num_rows(), kind)
                },
                |array| Ok(Arc::clone(array)),
            )
        })
        .collect::<Result<_>>()?;
    RecordBatch::try_new(Arc::clone(arrow_schema), arrays).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cells_core::edit::CellEdit;
    use cells_core::schema::parse_double;
    use cells_core::section::SectionKind;

    /// A sheet with nothing typed into it, which is most of them.
    fn untouched() -> Edits {
        Edits::default()
    }

    /// A column holding one value a row, which is most of them.
    const fn one(values: ColumnType) -> ColumnSchema {
        ColumnSchema::one(values)
    }

    fn close(left: f64, right: f64) -> bool {
        (left - right).abs() < 1e-9
    }

    fn fixture_path(name: &str) -> String {
        format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    fn load_fixture(name: &str) -> Result<SheetLoad> {
        load_any_model(&fixture_path(name), b',')
    }

    fn loaded(name: &str) -> SheetLoad {
        load_fixture(name).unwrap_or_else(|error| panic!("{name}: {error:#}"))
    }

    /// Somewhere to write, cleaned up by the test that made it. Named after the
    /// case so a failure leaves behind a file you can open.
    fn temp_path(name: &str) -> String {
        std::env::temp_dir().join(format!("cells-test-{name}")).to_string_lossy().into_owned()
    }

    fn parse_csv(text: &str) -> Model {
        cells_core::model::model_from_bytes(
            text.as_bytes().to_vec(),
            b',',
            "<inline>".to_owned(),
        )
    }

    /// The overlay those changes make, which is how a typed cell reaches a
    /// write now that nothing is spliced until one happens.
    fn typed(edits: &[CellEdit]) -> Edits {
        Edits::of(edits.iter())
    }

    fn edit(row: usize, col: usize, text: &str) -> CellEdit {
        CellEdit { row, col, text: text.to_owned() }
    }

    /// Every cell of both documents, so a round trip is judged on all of it
    /// rather than on the few cells a test thought to name.
    fn check_same_cells(before: &Model, after: &Model) {
        check_same_overlaid_cells(before, &untouched(), after);
    }

    /// The same, for a sheet that was typed into: what the write should have
    /// laid down is the document read through the overlay.
    fn check_same_overlaid_cells(before: &Model, edits: &Edits, after: &Model) {
        assert_eq!(after.doc.row_count(), before.doc.row_count());
        assert_eq!(after.doc.max_field_count, before.doc.max_field_count);
        for row in 0..before.doc.row_count() {
            for col in 0..before.doc.max_field_count {
                assert_eq!(
                    after.doc.cell(row, col),
                    edits.cell(&before.doc, row, col),
                    "at row {row} col {col}"
                );
            }
        }
    }

    #[test]
    fn a_parquet_file_is_recognised_by_what_it_holds_not_what_it_is_called() {
        assert!(looks_like_parquet(&fixture_path("report.parquet")));
        assert!(!looks_like_parquet(&fixture_path("report.csv")));
        assert!(!looks_like_parquet(&fixture_path("does-not-exist")));

        assert!(names_parquet("out.parquet"));
        assert!(names_parquet("out.pq"));
        assert!(!names_parquet("out.csv"));
    }

    #[test]
    fn a_parquet_sheet_holds_a_window_of_rows_rather_than_the_whole_file() {
        let load = loaded("report.parquet");
        let columns = load.model.doc.columns().expect("a Parquet sheet is columnar");

        // The header lives outside the window because every frame draws it.
        assert_eq!(columns.header, ["function", "cpu_time", "calls", "hot"]);
        assert_eq!(columns.total_rows, 6);
        assert_eq!(columns.window.first_row, 1);
        assert_eq!(columns.window.row_count(), 5);

        // The size reported is the file's, not the far larger text its cells
        // would come to.
        assert_eq!(
            columns.file_bytes,
            file_byte_size(&fixture_path("report.parquet")).unwrap_or(0)
        );
        assert!(load.model.doc.source().is_empty());

        // Five rows is fewer than a window, so this one is the whole file and
        // covers every row the grid can ask for.
        assert!(columns.window.covers(0, 5));
        assert!(!columns.window.covers(0, 6));
    }

    #[test]
    fn a_window_reads_the_rows_it_was_asked_for_and_no_others() {
        let load = loaded("report.parquet");
        let schema = load.schema.clone().expect("a Parquet sheet arrives with a schema");
        let path = fixture_path("report.parquet");

        // Rows 3 and 4 of the document, which are records 2 and 3 of the file.
        let window = decode_window(&path, &schema, 3, 2).expect("the window decodes");
        assert_eq!(window.first_row, 3);
        assert_eq!(window.row_count(), 2);

        let moved = with_window(load.model.clone(), window);
        assert_eq!(moved.doc.cell(3, 0), load.model.doc.cell(3, 0));
        assert_eq!(moved.doc.cell(4, 0), load.model.doc.cell(4, 0));
        // The header is outside the window and still readable.
        assert_eq!(moved.doc.cell(0, 0), "function");
        // Everything else is a row nobody asked to see.
        assert!(moved.doc.cell(1, 0).is_empty());
        assert!(moved.doc.cell(5, 0).is_empty());

        // Past the end is a short window rather than a failure.
        let tail = decode_window(&path, &schema, 5, 64).expect("the window decodes");
        assert_eq!(tail.row_count(), 1);
        let beyond = decode_window(&path, &schema, 99, 64).expect("the window decodes");
        assert_eq!(beyond.row_count(), 0);
    }

    /// A Parquet file with more rows than one window holds, so the window has
    /// to move to read all of it.
    fn windowed_file(rows: usize, path: &str) {
        let mut text = String::from("n,label\n");
        for row in 0..rows {
            let _ = writeln!(text, "{row},row-{row}");
        }
        let model = parse_csv(&text);
        write_model_as(path, &model, &untouched(), None, Compression::Snappy)
            .expect("the fixture writes");
    }

    #[test]
    fn the_window_walks_the_file_and_reads_every_row_as_it_was_written() {
        let path = temp_path("windowed.parquet");
        let rows = WINDOW_ROWS * 3 + 17;
        windowed_file(rows, &path);

        let load = load_any_model(&path, b',').expect("the file opens");
        let schema = load.schema.clone().expect("a Parquet sheet arrives with a schema");
        assert_eq!(load.model.doc.row_count(), rows + 1);

        // What is resident at open is one window, not the file.
        let opened = load.model.doc.columns().expect("columnar");
        assert_eq!(opened.window.first_row, 1);
        assert_eq!(opened.window.row_count(), WINDOW_ROWS);

        // Walk it end to end. Every row has to read as the file wrote it, and
        // every row outside the window has to read as nothing — an out-of-window
        // cell that quietly returned a neighbour would be the worst failure
        // this design can have.
        for start in (1..=rows).step_by(WINDOW_ROWS) {
            let window = decode_window(&path, &schema, start, WINDOW_ROWS)
                .expect("the window decodes");
            let moved = with_window(load.model.clone(), window);
            let last = (start + WINDOW_ROWS).min(rows + 1);

            assert_eq!(moved.doc.cell(0, 0), "n");
            for row in start..last {
                assert_eq!(moved.doc.cell(row, 0), (row - 1).to_string(), "row {row}");
                assert_eq!(moved.doc.cell(row, 1), format!("row-{}", row - 1));
            }
            if start > 1 {
                assert!(moved.doc.cell(start - 1, 0).is_empty(), "before {start}");
            }
            if last <= rows {
                assert!(moved.doc.cell(last, 0).is_empty(), "after {last}");
            }
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_edit_to_a_windowed_sheet_is_written_back_without_reading_it_all_in() {
        let path = temp_path("windowed-edit.parquet");
        let rows = WINDOW_ROWS * 3;
        windowed_file(rows, &path);

        let load = load_any_model(&path, b',').expect("the file opens");
        // A row far past the first window, so the write cannot be reading it
        // out of what is resident.
        let far = rows - 3;
        let edited = typed(&[edit(far, 1, "changed"), edit(0, 0, "index")]);

        let out = temp_path("windowed-edit-out.parquet");
        write_model_as(&out, &load.model, &edited, load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");

        let again = load_any_model(&out, b',').expect("the file reads back");
        let schema = again.schema.clone().expect("a schema");
        assert_eq!(again.model.doc.cell(0, 0), "index");

        let window = decode_window(&out, &schema, far - 1, 4).expect("the window decodes");
        let moved = with_window(again.model, window);
        assert_eq!(moved.doc.cell(far, 1), "changed");
        // Its neighbours came through the writer untouched.
        assert_eq!(moved.doc.cell(far - 1, 1), format!("row-{}", far - 2));
        assert_eq!(moved.doc.cell(far + 1, 1), format!("row-{far}"));

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_block_is_totalled_off_the_file_rather_than_out_of_the_window() {
        let path = temp_path("windowed-totals.parquet");
        let rows = WINDOW_ROWS * 3;
        // The totals below are written out rather than recomputed, so that the
        // test says what it expects rather than restating the code.
        assert_eq!(rows, 1536);
        windowed_file(rows, &path);

        let load = load_any_model(&path, b',').expect("the file opens");
        let schema = load.schema.clone().expect("a schema");
        let whole = CellRange {
            first_row: 0,
            last_row: load.model.doc.row_count(),
            first_col: 0,
            last_col: 1,
        };

        // 0 + 1 + ... + 1535, which is three times what the window holds.
        let totals = measure_range(&load.model, &untouched(), &schema, &whole)
            .expect("the scan succeeds")
            .expect("the block holds numbers");
        assert_eq!(totals.count, 1536);
        assert!(close(totals.sum, 1_178_880.0), "{}", totals.sum);
        assert!(close(totals.min, 0.0), "{}", totals.min);
        assert!(close(totals.max, 1535.0), "{}", totals.max);

        // A typed cell counts as what was typed, wherever in the file it is.
        let edited = typed(&[edit(rows - 2, 0, "1000000")]);
        let with_edit = measure_range(&load.model, &edited, &schema, &whole)
            .expect("the scan succeeds")
            .expect("the block holds numbers");
        assert_eq!(with_edit.count, 1536);
        assert!(close(with_edit.max, 1_000_000.0), "{}", with_edit.max);

        // A block that reaches no further than the header is answered without
        // touching the file at all.
        let header = CellRange { first_row: 0, last_row: 0, first_col: 0, last_col: 1 };
        assert_eq!(
            measure_range(&load.model, &untouched(), &schema, &header)
                .expect("the scan succeeds"),
            None
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_search_reads_the_file_and_wraps_at_both_ends() {
        let path = temp_path("windowed-search.parquet");
        let rows = WINDOW_ROWS * 3;
        windowed_file(rows, &path);

        let load = load_any_model(&path, b',').expect("the file opens");
        let schema = load.schema.clone().expect("a schema");
        let at = |row, col| CellAddress { col, row };
        let find = |needle: &str, from: CellAddress, direction: i32, include: bool| {
            find_in_file(&load.model, &untouched(), &schema, needle, from, direction, include)
                .expect("the scan succeeds")
        };

        // A value far past the window, which searching what is resident could
        // never find.
        assert_eq!(find("row-1500", at(0, 0), 1, true), Some(at(1501, 1)));

        // Forward from just past it wraps round to it again, because it is the
        // only match in the file.
        assert_eq!(find("row-1500", at(1501, 1), 1, false), Some(at(1501, 1)));

        // Backwards finds the last match before the cursor, and wraps to the
        // last in the file when there is none before it.
        assert_eq!(find("row-1500", at(1536, 0), -1, false), Some(at(1501, 1)));
        assert_eq!(find("row-1500", at(2, 0), -1, false), Some(at(1501, 1)));

        // With several matches it is the last one behind the cursor, not the
        // last in the file: `row-152` is also the head of `row-1520` and its
        // nine neighbours, all of which lie past row 1000.
        assert_eq!(find("row-152", at(1000, 0), -1, false), Some(at(153, 1)));
        assert_eq!(find("row-152", at(1000, 0), 1, false), Some(at(1521, 1)));

        // The header is a row of the sheet and is searched with the rest.
        assert_eq!(find("label", at(0, 0), 1, true), Some(at(0, 1)));
        assert_eq!(find("nothing here", at(0, 0), 1, true), None);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_column_is_measured_and_typed_without_a_byte_of_text_being_built() {
        let load = loaded("report.parquet");
        let section = load.model.sections.first().expect("one table");

        // `kernel_a` is the widest value in the function column, at eight.
        assert_eq!(load.model.column_width[0], 8);
        // The header is the floor: `calls` is five and its widest value, 4096,
        // is four.
        assert_eq!(load.model.column_width[2], 5);
        // And the values win where they are wider: `hot` is three and `false`
        // is five.
        assert_eq!(load.model.column_width[3], 5);

        // The type is what the file says it is rather than what parsing every
        // cell back out of text would have concluded.
        assert_eq!(section.columns[1].kind, CellType::Number);
        assert_eq!(section.columns[0].kind, CellType::Text);
        assert_eq!(section.columns[1].min_value, Some(0.0));
        assert_eq!(section.columns[1].max_value, Some(10.82));

        // Every row belongs to the one table, without a vector saying so per
        // row.
        assert_eq!(load.model.row_section, RowSections::OneTable);
        assert_eq!(load.model.section_index_for_row(0), Some(0));
        assert_eq!(load.model.section_index_for_row(5), Some(0));
        assert_eq!(load.model.section_index_for_row(6), None);
        assert_eq!(section.rows, SectionRows::Run { start: 1, end: 6 });
    }

    #[test]
    fn a_string_cell_holds_what_the_file_holds_and_is_quoted_only_on_the_way_out() {
        // The old path spelled the sheet out as CSV and tokenized it straight
        // back, so quotes it added came off again before anything saw them.
        // These are the values that would show their quotes if the columnar
        // path added them and left them on.
        let model = loaded("types.parquet").model;
        assert_eq!(model.doc.cell(3, 5), "has,comma");
        assert_eq!(model.doc.cell(2, 5), "has \"quotes\"");
        assert_eq!(model.doc.cell(4, 5), "line\nbreak");

        // And the column is measured at what it draws, not at what a CSV would
        // need to spell it.
        assert_eq!(model.column_width[5], display_width("has \"quotes\""));
    }

    #[test]
    fn a_parquet_file_opens_as_the_csv_it_would_have_been() {
        let model = loaded("report.parquet").model;
        let doc = &model.doc;

        // The header and five rows under it.
        assert_eq!(doc.row_count(), 6);
        assert_eq!(doc.max_field_count, 4);
        assert_eq!(doc.cell(0, 0), "function");
        assert_eq!(doc.cell(0, 1), "cpu_time");
        assert_eq!(doc.cell(1, 0), "main");
        assert_eq!(doc.cell(1, 1), "10.82");
        assert_eq!(doc.cell(1, 3), "true");
        assert_eq!(doc.cell(5, 1), "0");

        // The detector sees one ordinary table, which is what makes every other
        // part of cells work on it without being told where it came from.
        assert_eq!(model.sections.len(), 1);
        assert_eq!(model.sections[0].kind, SectionKind::Table);
        assert_eq!(model.sections[0].header_row, Some(0));
    }

    #[test]
    fn every_whitelisted_type_survives_the_trip_through_text() {
        let model = loaded("types.parquet").model;
        let doc = &model.doc;
        assert_eq!(doc.max_field_count, 15);

        assert_eq!(doc.cell(1, 0), "true");
        assert_eq!(doc.cell(2, 0), "false");
        // A null in a boolean column is unambiguous.
        assert_eq!(doc.cell(3, 0), "");

        assert_eq!(doc.cell(1, 1), "-2147483648");
        assert_eq!(doc.cell(3, 1), "2147483647");
        assert_eq!(doc.cell(1, 2), "-9223372036854775808");
        assert_eq!(doc.cell(3, 2), "9223372036854775807");
        assert_eq!(doc.cell(4, 2), "");

        // Shortest-round-trip, so the digits that matter are all there and no
        // others. Compared exactly rather than approximately: approximately is
        // the bug.
        assert_eq!(parse_double(doc.cell(1, 4)), Some(0.123_456_789_012_345_6));
        assert_eq!(parse_double(doc.cell(2, 4)), Some(1e308));
        assert_eq!(doc.cell(3, 3), "3");

        // A string keeps exactly what it held, delimiters and quotes and all.
        assert_eq!(doc.cell(1, 5), "plain");
        assert_eq!(doc.cell(2, 5), "has \"quotes\"");
        assert_eq!(doc.cell(3, 5), "has,comma");
        assert_eq!(doc.cell(4, 5), "line\nbreak");

        // Each unsigned column at the top of its range, and ts_ns past where a
        // signed 64 stops — the digits that would be a negative number, or a
        // rounded one, if either end of the trip narrowed them.
        assert_eq!(doc.cell(2, 6), "255");
        assert_eq!(doc.cell(2, 7), "65535");
        assert_eq!(doc.cell(2, 8), "4294967295");
        assert_eq!(doc.cell(2, 9), "9223372036854775808");
        assert_eq!(doc.cell(3, 9), "18446744073709551615");
        assert_eq!(doc.cell(4, 9), "");

        // The two floating point values that are not numbers, in both widths.
        for column in [10, 11] {
            assert_eq!(doc.cell(1, column), "NaN", "column {column}");
            assert_eq!(doc.cell(2, column), "inf", "column {column}");
            assert_eq!(doc.cell(3, column), "-inf", "column {column}");
            assert_eq!(doc.cell(4, column), "", "column {column}");
        }

        // A large string holds what an ordinary one does. Asserted value by
        // value because the failure it guards against is not a wrong cell but
        // an empty one.
        assert_eq!(doc.cell(1, 12), "3:256");
        assert_eq!(doc.cell(2, 12), "has,comma");
        assert_eq!(doc.cell(3, 12), "has \"quotes\"");
        assert_eq!(doc.cell(4, 12), "plain");

        // The narrow signed widths, at both ends of each range.
        assert_eq!(doc.cell(1, 13), "-128");
        assert_eq!(doc.cell(2, 13), "127");
        assert_eq!(doc.cell(1, 14), "-32768");
        assert_eq!(doc.cell(2, 14), "32767");
        assert_eq!(doc.cell(4, 14), "");
    }

    #[test]
    fn a_double_column_writes_back_the_values_that_are_not_numbers() {
        // A profiler writes NaN wherever a counter had nothing to report. Those
        // columns read fine; what this pins is that the sheet can then be
        // saved, which is the half that used to fail with `column gfxclk is
        // DOUBLE, and cannot hold NaN`.
        let load = loaded("types.parquet");
        let out = temp_path("not-a-number.parquet");

        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        assert_eq!(again.model.doc.cell(1, 11), "NaN");
        assert_eq!(again.model.doc.cell(2, 11), "inf");
        assert_eq!(again.model.doc.cell(3, 11), "-inf");
        check_same_cells(&load.model, &again.model);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_header_with_no_rows_under_it_is_still_a_table() {
        let load = loaded("empty.parquet");
        assert_eq!(load.model.doc.row_count(), 1);
        assert_eq!(load.model.doc.cell(0, 0), "name");
        assert_eq!(load.model.doc.cell(0, 1), "count");

        // A file cells can read is a file cells can write. The section
        // heuristics read a lone header row as a key and a value, which is why
        // the obstacle check measures the shape instead of asking them.
        assert_eq!(parquet_obstacle(&load.model, &untouched()), None);
        let out = temp_path("empty.parquet");
        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");
        check_same_cells(&load.model, &again.model);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_single_column_is_a_table_though_it_reads_like_a_banner() {
        let load = loaded("single_column.parquet");
        assert_eq!(load.model.doc.row_count(), 4);
        assert_eq!(load.model.doc.cell(0, 0), "count");
        assert_eq!(load.model.doc.cell(3, 0), "3");

        assert_eq!(parquet_obstacle(&load.model, &untouched()), None);
        let out = temp_path("single.parquet");
        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");
        check_same_cells(&load.model, &again.model);
        assert_eq!(
            again.schema.map(|s| s.columns),
            Some(vec![one(ColumnType::Int64)])
        );
        let _ = fs::remove_file(&out);

        // The same shape as a CSV, which is the direction the heuristics were
        // being asked about in the first place.
        assert_eq!(parquet_obstacle(&parse_csv("count\n1\n2\n3\n"), &untouched()), None);
    }

    #[test]
    fn a_list_column_opens_as_the_text_its_elements_spell() {
        let load = loaded("lists.parquet");
        let doc = &load.model.doc;
        assert_eq!(doc.row_count(), 5);
        assert_eq!(doc.max_field_count, 5);

        // The three cells that have to stay apart: a list with something in it,
        // the empty list, and the null that was never a list at all.
        assert_eq!(doc.cell(1, 0), "[3189236,3189300]");
        assert_eq!(doc.cell(2, 0), "[]");
        assert_eq!(doc.cell(3, 0), "");
        assert_eq!(doc.cell(4, 0), "[9223372036854775807]");

        // An element is spelled the way a column of them would spell it: the
        // narrow offsets of a LIST hold the same values as a LARGE_LIST's, a
        // double is shortest-round-trip inside a list too, and a negative
        // number keeps its sign.
        assert_eq!(doc.cell(1, 1), "[1,2]");
        assert_eq!(doc.cell(2, 1), "[-3]");
        assert_eq!(doc.cell(1, 2), "[0.1234567890123456,1e+308]");
        assert_eq!(doc.cell(3, 2), "[-0]");
        assert_eq!(doc.cell(1, 3), "[true,false]");
        assert_eq!(doc.cell(1, 4), "[0,255]");

        // A list is text: `[1,2]` is not a number, so nothing here scales a
        // heatmap or adds up.
        let section = load.model.sections.first().expect("one table");
        for column in &section.columns {
            assert_eq!(column.kind, CellType::Text, "{}", column.name);
            assert_eq!(column.min_value, None, "{}", column.name);
            assert_eq!(column.max_value, None, "{}", column.name);
        }

        // Measured at what the cells draw, which for a list is the punctuation
        // as well: `[9223372036854775807]` is 21 and the header is 12.
        assert_eq!(load.model.column_width[0], 21);
        assert_eq!(load.model.column_width[1], display_width("points"));
        assert_eq!(load.model.column_width[2], display_width("[0.1234567890123456,1e+308]"));
        assert_eq!(load.model.column_width[3], display_width("[true,false]"));
        assert_eq!(load.model.column_width[4], display_width("[0,255]"));
    }

    #[test]
    fn a_window_onto_a_list_column_reads_the_rows_it_was_asked_for() {
        // Where the batch does not start at the first row, so the offsets a row
        // reads its elements by are not the ones the file opens with.
        let load = loaded("lists.parquet");
        let schema = load.schema.clone().expect("a Parquet sheet arrives with a schema");
        let window = decode_window(&fixture_path("lists.parquet"), &schema, 3, 2)
            .expect("the window decodes");

        let moved = with_window(load.model, window);
        assert_eq!(moved.doc.cell(3, 0), "");
        assert_eq!(moved.doc.cell(4, 0), "[9223372036854775807]");
        assert_eq!(moved.doc.cell(4, 3), "[true]");
        assert_eq!(moved.doc.cell(3, 4), "");
    }

    #[test]
    fn a_list_column_is_written_back_with_the_offset_width_it_arrived_with() {
        let load = loaded("lists.parquet");
        let out = temp_path("lists.parquet");

        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Zstd)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        check_same_cells(&load.model, &again.model);
        // A LARGE_LIST that came back a LIST would be a column changed by being
        // looked at, so the shape is part of what a round trip has to keep.
        assert_eq!(again.schema, load.schema);
        assert_eq!(
            load.schema.map(|s| s.columns),
            Some(vec![
                ColumnSchema::list(ColumnType::Int64, true),
                ColumnSchema::list(ColumnType::Int64, false),
                ColumnSchema::list(ColumnType::Double, false),
                ColumnSchema::list(ColumnType::Bool, false),
                ColumnSchema::list(ColumnType::UInt8, true),
            ])
        );
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_list_cell_can_be_typed_into_and_comes_back_as_the_list_it_spells() {
        let load = loaded("lists.parquet");
        // A longer list than the file held, the empty list where a list was,
        // and the null where the empty list was.
        let edited = typed(&[
            edit(1, 0, "[7,8,9]"),
            edit(2, 0, "[]"),
            edit(4, 1, "[]"),
            edit(2, 1, ""),
        ]);
        let out = temp_path("lists-edited.parquet");

        write_model_as(&out, &load.model, &edited, load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        assert_eq!(again.model.doc.cell(1, 0), "[7,8,9]");
        assert_eq!(again.model.doc.cell(2, 0), "[]");
        assert_eq!(again.model.doc.cell(4, 1), "[]");
        assert_eq!(again.model.doc.cell(2, 1), "");
        check_same_overlaid_cells(&load.model, &edited, &again.model);
        assert_eq!(again.schema, load.schema);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_list_reads_by_what_its_elements_are_and_not_by_what_they_are_called() {
        // Parquet names the field its elements sit in `element`; not every
        // writer does, and one that does not describes the same column.
        let load = loaded("list_named.parquet");
        assert_eq!(load.model.doc.cell(1, 0), "[1,2]");
        assert_eq!(load.model.doc.cell(2, 0), "[3]");
        // Elements the file declared required rather than optional, which is the
        // other thing a writer is free to do.
        assert_eq!(load.model.doc.cell(1, 1), "[4]");
        assert_eq!(load.model.doc.cell(2, 1), "[5,6]");

        let out = temp_path("list-named.parquet");
        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");
        check_same_cells(&load.model, &again.model);

        // A save writes the name the format asks for, whichever it read. The
        // values are what a round trip promises; this is the one thing about
        // such a column that does not come back as it went in.
        let file = File::open(&out).expect("the written file opens");
        let written =
            ParquetRecordBatchReaderBuilder::try_new(file).expect("it is Parquet");
        for field in written.schema().fields() {
            let DataType::List(element) = field.data_type() else {
                panic!("{} is {}", field.name(), field.data_type())
            };
            assert_eq!(element.name(), "element");
            assert!(element.is_nullable());
        }
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_list_a_column_cannot_hold_stops_the_write_and_is_named() {
        let load = loaded("lists.parquet");
        let out = temp_path("lists-violation.parquet");
        // A word where an element should be, a number that is not one of these
        // elements, and the empty element that would be written as a null.
        for text in ["[1,two]", "[1.5]", "[1,]", "1,2"] {
            let failure = write_model_as(
                &out,
                &load.model,
                &typed(&[edit(2, 0, text)]),
                load.schema.as_ref(),
                Compression::Snappy,
            )
            .expect_err("the value does not fit");
            let message = format!("{failure:#}");
            assert!(message.contains("A3"), "{text}: {message}");
            assert!(message.contains("dispatch_ids"), "{text}: {message}");
            assert!(message.contains("LARGE_LIST<INT64>"), "{text}: {message}");
            assert!(!std::path::Path::new(&out).exists(), "{text}");
        }
    }

    #[test]
    fn a_list_column_written_to_a_csv_name_comes_out_quoted_and_reads_back_the_same() {
        let load = loaded("lists.parquet");
        let out = temp_path("lists.csv");

        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        // The separator inside a list is the delimiter of the file it is going
        // into, so the cell has to be quoted on the way out.
        let text = fs::read_to_string(&out).expect("the file reads");
        assert!(text.contains("\"[3189236,3189300]\""), "{text}");

        let again = load_any_model(&out, b',').expect("the file reads back");
        check_same_cells(&load.model, &again.model);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_type_that_text_cannot_carry_is_refused_by_name() {
        // arrow-rs spells its own types, so these are its names rather than
        // Arrow C++'s `decimal128(9, 2)`, `timestamp[us]` and
        // `list<item: list<item: int64>>`.
        let refused = [
            ("decimal.parquet", "Decimal128(9, 2)"),
            ("timestamp.parquet", "Timestamp(\u{b5}s)"),
            // A list of values is held; a list of lists is not, because its
            // elements are not values. Nor is a list of strings, where a comma
            // inside an element would need a quoting rule invented for the
            // inside of a cell.
            ("nested.parquet", "List(List(Int64, field: 'element')"),
            ("list_strings.parquet", "List(Utf8, field: 'element')"),
            ("struct.parquet", "Struct"),
        ];
        for (fixture, mentioned) in refused {
            let failure = load_fixture(fixture).expect_err("the type is refused");
            let text = format!("{failure:#}");
            assert!(text.contains(mentioned), "{fixture}: {text}");
        }
    }

    #[test]
    fn a_null_in_a_string_column_is_refused_with_or_without_statistics() {
        // The first is caught from the footer, the second only after decoding,
        // because it was written with no statistics to be caught from.
        for fixture in ["string_nulls.parquet", "no_stats.parquet"] {
            let failure = load_fixture(fixture).expect_err("the nulls are refused");
            let text = format!("{failure:#}");
            assert!(text.contains("holds nulls"), "{fixture}: {text}");
            assert!(text.contains("column name"), "{fixture}: {text}");
        }
    }

    #[test]
    fn a_null_inside_a_list_is_refused_though_a_null_list_is_not() {
        // The empty cell is the null list and `[]` is the empty one, so a list
        // column's own nulls are no trouble — lists.parquet holds one and opens.
        // A null *element* is the same text as an empty one, and there the file
        // could not be read back as what it was.
        let failure = load_fixture("list_nulls.parquet").expect_err("the null is refused");
        let text = format!("{failure:#}");
        assert!(text.contains("null inside a list"), "{text}");
        assert!(text.contains("column points"), "{text}");
    }

    #[test]
    fn writing_a_parquet_sheet_back_leaves_every_value_as_it_was() {
        let load = loaded("types.parquet");
        let out = temp_path("roundtrip.parquet");

        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        check_same_cells(&load.model, &again.model);
        assert_eq!(again.schema, load.schema);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_retained_schema_keeps_a_double_column_from_narrowing_to_an_integer() {
        // Every value in this column is whole, so inferring from the text would
        // make it an integer column. The schema it arrived with says otherwise.
        let load = loaded("report.parquet");
        assert!(load.schema.is_some());
        let out = temp_path("retained.parquet");

        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");
        assert_eq!(
            again.schema.and_then(|s| s.columns.get(1).copied()),
            Some(one(ColumnType::Double))
        );

        // Inferring instead would have called it something narrower, which is
        // the whole reason the schema is kept.
        let inferred = infer_schema(&load.model, &untouched());
        assert_eq!(inferred.columns.get(2).copied(), Some(one(ColumnType::Int64)));
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn an_edit_changes_one_value_and_leaves_the_rest_alone() {
        let load = loaded("report.parquet");
        let edited = typed(&[edit(2, 1, "99.5")]);
        let out = temp_path("edited.parquet");

        write_model_as(&out, &load.model, &edited, load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        assert_eq!(again.model.doc.cell(2, 1), "99.5");
        // The typed value went in and nothing else moved, though the document
        // the write read from still holds what the file did.
        assert_eq!(load.model.doc.cell(2, 1), "7.5");
        check_same_overlaid_cells(&load.model, &edited, &again.model);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_value_its_column_cannot_hold_stops_the_write_and_is_named() {
        let load = loaded("report.parquet");
        let edited = typed(&[edit(2, 2, "many")]);
        let out = temp_path("violation.parquet");

        let failure =
            write_model_as(&out, &load.model, &edited, load.schema.as_ref(), Compression::Snappy)
                .expect_err("the value does not fit");
        let text = format!("{failure:#}");
        // The cell, as the grid names it; the column, as the file does.
        assert!(text.contains("C3"), "{text}");
        assert!(text.contains("calls"), "{text}");
        assert!(text.contains("INT64"), "{text}");
        assert!(!std::path::Path::new(&out).exists());
    }

    #[test]
    fn editing_the_header_row_renames_the_column() {
        let load = loaded("report.parquet");
        let renamed = typed(&[edit(0, 0, "symbol")]);
        let out = temp_path("renamed.parquet");

        write_model_as(&out, &load.model, &renamed, load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        assert_eq!(again.model.doc.cell(0, 0), "symbol");
        assert_eq!(again.model.doc.cell(1, 0), "main");
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn only_a_file_that_is_one_fixed_schema_table_converts() {
        let tidy = parse_csv("name,count,ratio\nalpha,1,0.5\nbeta,2,1.5\n");
        assert_eq!(parquet_obstacle(&tidy, &untouched()), None);

        let schema = infer_schema(&tidy, &untouched());
        assert_eq!(
            schema.columns,
            vec![one(ColumnType::String), one(ColumnType::Int64), one(ColumnType::Double)]
        );
    }

    #[test]
    fn a_stack_of_tables_is_refused_and_says_which_problem_it_has() {
        let report = load_model(&fixture_path("report.csv"), b',')
            .unwrap_or_else(|error| panic!("{error}"));
        let obstacle = parquet_obstacle(&report, &untouched()).expect("a stack of tables is refused");
        assert!(obstacle.contains("separate tables"), "{obstacle}");
    }

    #[test]
    fn a_ragged_or_unnamed_table_is_refused_for_what_is_wrong_with_it() {
        let ragged = parquet_obstacle(&parse_csv("a,b,c\n1,2,3\n4,5\n"), &untouched())
            .expect("a ragged table is refused");
        assert!(ragged.contains("fields"), "{ragged}");

        let repeated = parquet_obstacle(&parse_csv("a,b,a\n1,2,3\n4,5,6\n"), &untouched())
            .expect("a repeated name is refused");
        assert!(repeated.contains("both named"), "{repeated}");
    }

    #[test]
    fn a_csv_converts_to_parquet_and_reads_back_as_the_same_cells() {
        let source = parse_csv(
            "name,count,ratio,flag\nalpha,1,0.5,true\nbeta,2,1.5,false\ngamma,,,\n",
        );
        let out = temp_path("converted.parquet");

        write_model_as(&out, &source, &untouched(), None, Compression::Zstd)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        check_same_cells(&source, &again.model);
        let columns = again.schema.map(|s| s.columns).unwrap_or_default();
        assert_eq!(columns.get(1).copied(), Some(one(ColumnType::Int64)));
        assert_eq!(columns.get(3).copied(), Some(one(ColumnType::Bool)));
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn a_column_of_integers_past_the_signed_range_converts_without_rounding() {
        // As a DOUBLE the last of these would come back as
        // 18446744073709552000, so the type it earns is the whole point.
        let source = parse_csv("ts_ns\n0\n9223372036854775808\n18446744073709551615\n");
        assert_eq!(
            infer_schema(&source, &untouched()).columns,
            vec![one(ColumnType::UInt64)]
        );

        let out = temp_path("unsigned.parquet");
        write_model_as(&out, &source, &untouched(), None, Compression::Snappy)
            .expect("the write succeeds");
        let again = load_any_model(&out, b',').expect("the file reads back");

        check_same_cells(&source, &again.model);
        assert_eq!(again.schema.map(|s| s.columns), Some(vec![one(ColumnType::UInt64)]));
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn an_unsigned_column_refuses_a_negative_cell_by_name() {
        let load = loaded("types.parquet");
        let edited = typed(&[edit(1, 9, "-1")]);
        let out = temp_path("negative.parquet");

        let failure =
            write_model_as(&out, &load.model, &edited, load.schema.as_ref(), Compression::Snappy)
                .expect_err("a negative value does not fit an unsigned column");
        let text = format!("{failure:#}");
        assert!(text.contains("J2"), "{text}");
        assert!(text.contains("ts_ns"), "{text}");
        assert!(text.contains("UINT64"), "{text}");
        assert!(!std::path::Path::new(&out).exists());
    }

    #[test]
    fn a_parquet_sheet_written_to_a_csv_name_comes_out_as_csv() {
        let load = loaded("report.parquet");
        let out = temp_path("exported.csv");

        write_model_as(&out, &load.model, &untouched(), load.schema.as_ref(), Compression::Snappy)
            .expect("the write succeeds");
        assert!(!looks_like_parquet(&out));

        let again = load_any_model(&out, b',').expect("the file reads back");
        assert_eq!(again.schema, None);
        check_same_cells(&load.model, &again.model);
        let _ = fs::remove_file(&out);
    }
}
