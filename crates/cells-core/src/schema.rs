//! The Parquet column types a text document can hold without losing anything.
//!
//! Each has a text form that reads back as the value it came from, which is
//! what lets the grid keep every cell as text and still write the file out
//! again. Types with no such form — DECIMAL, TIMESTAMP, binary, a struct, a map
//! — are refused at the door rather than represented approximately here.
//!
//! A column holds one value a row or a list of them, which is the one piece of
//! nesting that does have an exact text form: `[1,2]` is the two numbers and
//! nothing else, `[]` is the empty list and an empty cell is the null. Which
//! rules out a list of strings, where a comma inside an element would need a
//! quoting rule invented for the inside of a cell, and a list holding a null
//! element, which is the same text as an empty one.
//!
//! Integers are parsed into `i128` and narrowed to their column at the edge,
//! because the widths on offer run from `u8` to `u64` and no 64-bit type spans
//! both `i64::MIN` and `u64::MAX`.

use std::fmt::Write as _;

use crate::types::trim_ascii;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Float,
    Double,
    String,
}

impl ColumnType {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bool => "BOOLEAN",
            Self::Int8 => "INT8",
            Self::Int16 => "INT16",
            Self::Int32 => "INT32",
            Self::Int64 => "INT64",
            Self::UInt8 => "UINT8",
            Self::UInt16 => "UINT16",
            Self::UInt32 => "UINT32",
            Self::UInt64 => "UINT64",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            Self::String => "STRING",
        }
    }
}

/// How many of those values one row of a column holds.
///
/// `large` says which offset width the file's lists were written with. It is
/// kept for the same reason the value type is: a save writes back the types it
/// read, and a `LARGE_LIST` that came back a `LIST` would be a column quietly
/// changed by looking at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    One,
    List {
        large: bool,
    },
}

/// What one column holds: values of a type, one a row or a list of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnSchema {
    pub values: ColumnType,
    pub shape: Shape,
}

impl ColumnSchema {
    pub const fn one(values: ColumnType) -> Self {
        Self { values, shape: Shape::One }
    }

    pub const fn list(values: ColumnType, large: bool) -> Self {
        Self { values, shape: Shape::List { large } }
    }

    /// What a refusal calls the column, in the file's own vocabulary.
    pub fn name(self) -> String {
        let values = self.values.name();
        match self.shape {
            Shape::One => values.to_owned(),
            Shape::List { large: false } => format!("LIST<{values}>"),
            Shape::List { large: true } => format!("LARGE_LIST<{values}>"),
        }
    }
}

/// A Parquet sheet's column types, in column order.
///
/// Names are deliberately absent: they live in the document's header row, so
/// renaming a column is an ordinary cell edit rather than a change to something
/// held off to one side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableSchema {
    pub columns: Vec<ColumnSchema>,
}

/// How a Parquet write compresses.
///
/// Sits beside the delimiter as a description of how a file is written rather
/// than of what it holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Compression {
    #[default]
    Snappy,
    Zstd,
    None,
}

pub fn parse_compression(name: &str) -> Option<Compression> {
    match name {
        "snappy" => Some(Compression::Snappy),
        "zstd" => Some(Compression::Zstd),
        "none" | "uncompressed" => Some(Compression::None),
        _ => None,
    }
}

/// Deliberately stricter than [`crate::types::parse_number`].
///
/// That one accepts a trailing `%` because uProf writes ratios that way.
/// Storing "50%" as the number 50 would be a silent change to the data, so
/// these refuse it.
pub fn parse_boolean(text: &str) -> Option<bool> {
    let trimmed = trim_ascii(text);
    if trimmed.eq_ignore_ascii_case("true") {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// Wider than any column, so the value arrives before its column's range is
/// consulted rather than being lost on the way in.
///
/// An unsigned 64-bit column reaches past `i64::MAX` and a signed one past
/// zero, so no 64-bit type holds both ends; `i128` holds every integer column
/// exactly, and each one narrows to its own at the edge where it is written.
pub fn parse_integer(text: &str) -> Option<i128> {
    // A file is entitled to write a leading '+'.
    let trimmed = trim_ascii(text);
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i128>().ok()
}

/// The values that column can hold, when what it holds is integers.
///
/// One table rather than a bound repeated at every place that checks one, so a
/// column cannot be refused a value here and given it somewhere else. Absent
/// for the types that hold something other than integers.
fn integer_range(column: ColumnType) -> Option<(i128, i128)> {
    match column {
        ColumnType::Int8 => Some((i128::from(i8::MIN), i128::from(i8::MAX))),
        ColumnType::Int16 => Some((i128::from(i16::MIN), i128::from(i16::MAX))),
        ColumnType::Int32 => Some((i128::from(i32::MIN), i128::from(i32::MAX))),
        ColumnType::Int64 => Some((i128::from(i64::MIN), i128::from(i64::MAX))),
        ColumnType::UInt8 => Some((0, i128::from(u8::MAX))),
        ColumnType::UInt16 => Some((0, i128::from(u16::MAX))),
        ColumnType::UInt32 => Some((0, i128::from(u32::MAX))),
        ColumnType::UInt64 => Some((0, i128::from(u64::MAX))),
        ColumnType::Bool | ColumnType::Float | ColumnType::Double | ColumnType::String => {
            None
        }
    }
}

pub fn parse_double(text: &str) -> Option<f64> {
    let trimmed = trim_ascii(text);
    let number = trimmed.strip_prefix('+').unwrap_or(trimmed);
    // `parse` also accepts "inf" and "nan"; a column of words would otherwise
    // infer as a double column on the strength of one cell spelled "nan".
    let lead = number.strip_prefix('-').unwrap_or(number).chars().next()?;
    if !lead.is_ascii_digit() && lead != '.' {
        return None;
    }
    number.parse::<f64>().ok()
}

/// A double as a column of doubles reads it, the two values that are not
/// numbers included.
///
/// Deliberately looser than [`parse_double`], because the two answer different
/// questions. Deciding a column's type from its cells has to refuse `nan` and
/// `inf` or a column of words becomes a double on the strength of one of them.
/// A column that already *is* a double has no such doubt: `NaN` there is what
/// the file held and what [`format_double`] wrote it as, and refusing it would
/// mean a file cells can read is a file cells cannot save.
pub fn parse_double_cell(text: &str) -> Option<f64> {
    let trimmed = trim_ascii(text);
    let number = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if number.is_empty() {
        return None;
    }
    number.parse::<f64>().ok()
}

/// Rewrites Rust's `1e308` as the `1e+308` a C-style shortest form would use.
///
/// Sign always present, exponent at least two digits.
fn c_style_exponent(scientific: &str) -> String {
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific.to_owned();
    };
    let (sign, digits) =
        exponent.strip_prefix('-').map_or(('+', exponent), |rest| ('-', rest));
    let padding = if digits.len() < 2 { "0" } else { "" };
    format!("{mantissa}e{sign}{padding}{digits}")
}

/// Shortest text that reads back as the same value.
///
/// Without this a double is written out at a precision that either loses bits
/// or invents them, and a column of untouched values would change every time
/// the file was saved.
///
/// Rust's `Display` is shortest-round-trip but always positional, so `1e308`
/// comes out as three hundred and nine digits. Picking the shorter of the two
/// spellings is what a C `to_chars` does, and it is the difference between a
/// six-character cell and one that widens its column to 309.
pub fn format_double(value: f64) -> String {
    let positional = format!("{value}");
    let scientific = c_style_exponent(&format!("{value:e}"));
    if scientific.len() < positional.len() { scientific } else { positional }
}

pub fn format_float(value: f32) -> String {
    let positional = format!("{value}");
    let scientific = c_style_exponent(&format!("{value:e}"));
    if scientific.len() < positional.len() { scientific } else { positional }
}

/// What [`c_style_exponent`] would make of a `{:e}` form, counted rather than
/// built: the sign it always writes, and the second exponent digit it pads to.
///
/// A form with no exponent at all — `inf`, `NaN` — is left as it is, which is
/// what that function does with it.
fn scientific_width(raw: &str) -> usize {
    let Some((_, exponent)) = raw.split_once('e') else { return raw.len() };
    let digits = exponent.strip_prefix('-').unwrap_or(exponent).len();
    raw.len() + usize::from(!exponent.starts_with('-')) + usize::from(digits < 2)
}

/// How wide [`format_double`] spells a value, without building the text.
///
/// Measuring a Parquet file's columns spells every value of every float column
/// — sixty-four million of them on a large one — and wants nothing but the
/// length. Three `String`s a value was most of what opening such a file cost.
///
/// `scratch` is reused across the column, so the whole pass allocates once.
/// Float text is ASCII, so bytes and characters are the same count here.
pub fn double_width(value: f64, scratch: &mut String) -> usize {
    scratch.clear();
    let _ = write!(scratch, "{value}");
    let positional = scratch.len();
    scratch.clear();
    let _ = write!(scratch, "{value:e}");
    positional.min(scientific_width(scratch))
}

pub fn float_width(value: f32, scratch: &mut String) -> usize {
    scratch.clear();
    let _ = write!(scratch, "{value}");
    let positional = scratch.len();
    scratch.clear();
    let _ = write!(scratch, "{value:e}");
    positional.min(scientific_width(scratch))
}

/// The brackets a list cell opens and closes with, and what separates its
/// elements.
///
/// One definition for both directions: the writer spells a list with these and
/// [`list_elements`] reads it back by them.
pub const LIST_OPEN: char = '[';
pub const LIST_CLOSE: char = ']';
pub const LIST_SEPARATOR: char = ',';

/// The elements that list cell holds, or `None` when the text is not a list at
/// all.
///
/// `[]` holds nothing, which is why the split is skipped for it: splitting an
/// empty inside would report one empty element and an empty list would read as
/// a list of one null. Everything else is the text between the separators,
/// element for element, and an empty one is refused by [`fits_column`] rather
/// than quietly taken for a null.
pub fn list_elements(text: &str) -> Option<impl Iterator<Item = &str>> {
    let inside = trim_ascii(text).strip_prefix(LIST_OPEN)?.strip_suffix(LIST_CLOSE)?;
    let filled = (!inside.is_empty()).then(|| inside.split(LIST_SEPARATOR));
    Some(filled.into_iter().flatten())
}

/// Whether that text can be stored in that column.
///
/// An empty cell fits anything: in a numeric, boolean or list column it is the
/// null, and in a string column it is the empty string.
///
/// A list fits when every element does and none of them is empty. An empty
/// element would be written as a null, and a null element reads back as the
/// empty text it cannot be told from — which is why a file holding one is
/// turned away at the door and why one cannot be typed in here either.
pub fn fits_column(text: &str, column: ColumnSchema) -> bool {
    match column.shape {
        Shape::One => fits_value(text, column.values),
        Shape::List { .. } => {
            trim_ascii(text).is_empty()
                || list_elements(text).is_some_and(|mut elements| {
                    elements.all(|element| {
                        !trim_ascii(element).is_empty()
                            && fits_value(element, column.values)
                    })
                })
        }
    }
}

/// Whether that text can be stored as one value of that type.
fn fits_value(text: &str, column: ColumnType) -> bool {
    if trim_ascii(text).is_empty() {
        return true;
    }
    match column {
        ColumnType::Bool => parse_boolean(text).is_some(),
        ColumnType::Int8
        | ColumnType::Int16
        | ColumnType::Int32
        | ColumnType::Int64
        | ColumnType::UInt8
        | ColumnType::UInt16
        | ColumnType::UInt32
        | ColumnType::UInt64 => integer_range(column).is_some_and(|(low, high)| {
            parse_integer(text).is_some_and(|value| (low..=high).contains(&value))
        }),
        ColumnType::Float | ColumnType::Double => parse_double_cell(text).is_some(),
        ColumnType::String => true,
    }
}

/// Whether that cell is evidence for a column of this type, which is a stricter
/// question than whether such a column could hold it.
///
/// `nan` and `inf` are the whole difference: a DOUBLE column holds them, but a
/// column is not made a DOUBLE by containing one. Inference is the only caller,
/// because it is the only place where the type is still in doubt.
fn commits_to_column(text: &str, column: ColumnType) -> bool {
    if matches!(column, ColumnType::Float | ColumnType::Double) {
        return trim_ascii(text).is_empty() || parse_double(text).is_some();
    }
    fits_value(text, column)
}

/// The narrowest type that holds every one of those cells.
///
/// Empty cells commit to nothing, so a column of them is a string column, and a
/// column that mixes numbers with words is a string column too.
pub fn narrowest_column_type(cells: &[&str]) -> ColumnType {
    if cells.iter().all(|cell| trim_ascii(cell).is_empty()) {
        return ColumnType::String;
    }
    // A column earns the narrowest type every one of its cells can hold, so one
    // word in a column of integers makes the whole column text, which is what a
    // reader of the file would say it was. Empty cells hold in any column, so
    // they are no obstacle to a narrow one.
    //
    // UINT64 sits behind INT64 and ahead of DOUBLE: a column of ordinary
    // integers is signed as it always was, and one that runs past `i64::MAX`
    // stays exact rather than falling through to a double that cannot spell it.
    [ColumnType::Bool, ColumnType::Int64, ColumnType::UInt64, ColumnType::Double]
        .into_iter()
        .find(|&candidate| cells.iter().all(|cell| commits_to_column(cell, candidate)))
        .unwrap_or(ColumnType::String)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_for_a_schema_is_stricter_than_a_number_for_the_grid() {
        // `parse_number` accepts a trailing '%' because uProf writes ratios
        // that way. Storing "50%" as 50 would change the data, so the schema
        // refuses it.
        assert_eq!(parse_double("50%"), None);
        assert_eq!(parse_integer("50%"), None);

        // A tail of any kind is a refusal rather than a value with its end
        // dropped.
        assert_eq!(parse_integer("12kg"), None);
        assert_eq!(parse_double("1.5 seconds"), None);

        // "inf" and "nan" are words, and a column of words is not a column of
        // numbers.
        assert_eq!(parse_double("nan"), None);
        assert_eq!(parse_double("inf"), None);

        assert_eq!(parse_integer("  -42 "), Some(-42));
        assert_eq!(parse_integer("+42"), Some(42));
        assert_eq!(parse_double("+1.5"), Some(1.5));
        assert_eq!(parse_double("-1e-3"), Some(-0.001));
        assert_eq!(parse_double(".5"), Some(0.5));
    }

    #[test]
    fn true_and_false_are_the_only_booleans_in_any_case() {
        assert_eq!(parse_boolean("true"), Some(true));
        assert_eq!(parse_boolean("TRUE"), Some(true));
        assert_eq!(parse_boolean(" False "), Some(false));
        assert_eq!(parse_boolean("yes"), None);
        assert_eq!(parse_boolean("1"), None);
    }

    #[test]
    fn a_double_column_holds_the_values_that_are_not_numbers_though_none_infers_one() {
        // What a column of doubles can hold: the two values a float has that
        // are not numbers, spelled the way `format_double` writes them.
        assert!(parse_double_cell("NaN").is_some_and(f64::is_nan));
        assert_eq!(parse_double_cell("inf"), Some(f64::INFINITY));
        assert_eq!(parse_double_cell("-inf"), Some(f64::NEG_INFINITY));
        assert!(fits_value("NaN", ColumnType::Double));
        assert!(fits_value("-inf", ColumnType::Float));

        // Still not a number, and still not a column of numbers: a cell
        // spelled "nan" is no reason to call a column of words a double.
        assert_eq!(parse_double("nan"), None);
        assert_eq!(narrowest_column_type(&["NaN", "1.5"]), ColumnType::String);
        assert_eq!(narrowest_column_type(&["NaN", "NaN"]), ColumnType::String);
        assert_eq!(narrowest_column_type(&["1.5", "2.5"]), ColumnType::Double);

        // A word is a word whichever column is asking.
        assert_eq!(parse_double_cell("hello"), None);
        assert_eq!(parse_double_cell(""), None);
        assert!(!fits_value("hello", ColumnType::Double));
    }

    #[test]
    fn a_double_written_out_reads_back_as_the_same_double() {
        let awkward = [0.1, 0.123_456_789_012_345_6, 1e308, -0.0, f64::MIN_POSITIVE, f64::MAX];
        for value in awkward {
            assert_eq!(parse_double(&format_double(value)), Some(value), "{value}");
        }
        let single = parse_double(&format_float(0.1_f32)).unwrap_or_default();
        assert!((single - 0.1).abs() < 1e-7);
        assert_eq!(format_double(3.0), "3");
    }

    #[test]
    fn a_double_is_measured_without_being_spelled() {
        let mut scratch = String::new();
        let awkward = [
            0.1,
            0.300_000_000_000_000_04,
            0.123_456_789_012_345_6,
            1e308,
            -1e308,
            1.5e-7,
            -0.0,
            3.0,
            0.0,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for value in awkward {
            assert_eq!(
                double_width(value, &mut scratch),
                format_double(value).len(),
                "{value}"
            );
        }
        for value in [0.1_f32, 1e30, -1e-30, 3.0, 0.0, f32::MAX, f32::NAN] {
            assert_eq!(
                float_width(value, &mut scratch),
                format_float(value).len(),
                "{value}"
            );
        }
    }

    #[test]
    fn an_empty_cell_fits_any_column() {
        for column in [
            ColumnType::Bool,
            ColumnType::Int8,
            ColumnType::Int16,
            ColumnType::Int32,
            ColumnType::Int64,
            ColumnType::UInt8,
            ColumnType::UInt16,
            ColumnType::UInt32,
            ColumnType::UInt64,
            ColumnType::Float,
            ColumnType::Double,
            ColumnType::String,
        ] {
            assert!(fits_value("", column), "{column:?}");
            assert!(fits_value("   ", column), "{column:?}");
        }
    }

    #[test]
    fn a_column_holds_only_what_its_type_can_carry() {
        assert!(fits_value("42", ColumnType::Int64));
        assert!(!fits_value("42.5", ColumnType::Int64));
        assert!(!fits_value("hello", ColumnType::Int64));

        // An int32 column is bounded by more than the spelling of the number.
        assert!(fits_value("2147483647", ColumnType::Int32));
        assert!(!fits_value("2147483648", ColumnType::Int32));

        // Every width is bounded at both ends, the narrow signed ones included.
        assert!(fits_value("-128", ColumnType::Int8));
        assert!(!fits_value("-129", ColumnType::Int8));
        assert!(fits_value("127", ColumnType::Int8));
        assert!(!fits_value("128", ColumnType::Int8));
        assert!(fits_value("-32768", ColumnType::Int16));
        assert!(!fits_value("-32769", ColumnType::Int16));
        assert!(fits_value("32767", ColumnType::Int16));
        assert!(!fits_value("32768", ColumnType::Int16));

        assert!(fits_value("42", ColumnType::Double));
        assert!(fits_value("anything at all", ColumnType::String));
    }

    #[test]
    fn a_list_cell_reads_back_as_the_elements_it_was_spelled_from() {
        let elements = |text| list_elements(text).map(Iterator::collect::<Vec<_>>);

        assert_eq!(elements("[1,2,3]"), Some(vec!["1", "2", "3"]));
        assert_eq!(elements("[1]"), Some(vec!["1"]));

        // The empty list and the null are different cells, which is the whole
        // reason the brackets are written at all.
        assert_eq!(elements("[]"), Some(Vec::new()));
        assert_eq!(elements(""), None);

        // A cell that is not a list is not one half of a list either.
        assert_eq!(elements("1,2"), None);
        assert_eq!(elements("[1,2"), None);
        assert_eq!(elements("1,2]"), None);

        // An element keeps its own spelling: the elements are split out here and
        // parsed by whatever type the column holds.
        assert_eq!(elements("[ 1 , 2 ]"), Some(vec![" 1 ", " 2 "]));
        assert_eq!(elements("[-inf,NaN]"), Some(vec!["-inf", "NaN"]));
    }

    #[test]
    fn a_list_column_holds_lists_of_what_its_elements_can_carry() {
        let ints = ColumnSchema::list(ColumnType::Int64, true);
        assert!(fits_column("[1,2,3]", ints));
        assert!(fits_column("[]", ints));
        // The null list, the same empty cell a null number is.
        assert!(fits_column("", ints));

        // Every element is held to the column's type, and a list is not a
        // number however much it looks like a row of them.
        assert!(!fits_column("[1,two]", ints));
        assert!(!fits_column("[1.5]", ints));
        assert!(!fits_column("1,2", ints));
        assert!(!fits_column("[1,2", ints));

        // An empty element would be written as a null and read back as this
        // same empty text, so it is not a value a list can hold.
        assert!(!fits_column("[1,]", ints));
        assert!(!fits_column("[,]", ints));

        // The narrow widths bound a list's elements as they bound a column's
        // values, and a scalar column is still no place for a list.
        let small = ColumnSchema::list(ColumnType::Int8, false);
        assert!(fits_column("[127,-128]", small));
        assert!(!fits_column("[128]", small));
        assert!(!fits_column("[1,2]", ColumnSchema::one(ColumnType::Int64)));
    }

    #[test]
    fn a_column_says_what_it_is_in_the_words_a_refusal_uses() {
        assert_eq!(ColumnSchema::one(ColumnType::Int64).name(), "INT64");
        assert_eq!(ColumnSchema::list(ColumnType::Int64, false).name(), "LIST<INT64>");
        assert_eq!(
            ColumnSchema::list(ColumnType::Double, true).name(),
            "LARGE_LIST<DOUBLE>"
        );
    }

    #[test]
    fn an_unsigned_column_holds_what_a_signed_one_cannot_and_nothing_below_zero() {
        // The range an int64 has no room for is the reason these types exist.
        assert!(!fits_value("18446744073709551615", ColumnType::Int64));
        assert!(fits_value("18446744073709551615", ColumnType::UInt64));
        assert!(fits_value("9223372036854775808", ColumnType::UInt64));
        assert!(!fits_value("18446744073709551616", ColumnType::UInt64));

        // Nothing unsigned goes below zero, however small the number.
        for column in
            [ColumnType::UInt8, ColumnType::UInt16, ColumnType::UInt32, ColumnType::UInt64]
        {
            assert!(!fits_value("-1", column), "{column:?}");
            assert!(fits_value("0", column), "{column:?}");
        }

        assert!(fits_value("255", ColumnType::UInt8));
        assert!(!fits_value("256", ColumnType::UInt8));
        assert!(fits_value("65535", ColumnType::UInt16));
        assert!(!fits_value("65536", ColumnType::UInt16));
        assert!(fits_value("4294967295", ColumnType::UInt32));
        assert!(!fits_value("4294967296", ColumnType::UInt32));

        // A number wider than any column is a refusal rather than a wrapped
        // value, which is what parsing into i128 first buys.
        assert_eq!(parse_integer("18446744073709551615"), Some(18_446_744_073_709_551_615));
        assert_eq!(parse_integer("340282366920938463463374607431768211456"), None);
    }

    #[test]
    fn a_column_earns_the_narrowest_type_all_of_its_cells_can_hold() {
        assert_eq!(narrowest_column_type(&["1", "2", "3"]), ColumnType::Int64);
        assert_eq!(narrowest_column_type(&["1", "2.5"]), ColumnType::Double);
        assert_eq!(narrowest_column_type(&["true", "false"]), ColumnType::Bool);
        assert_eq!(narrowest_column_type(&["1", "2", "three"]), ColumnType::String);

        // Empty cells are no obstacle to a narrow column, but a column of
        // nothing but empty cells has committed to nothing and stays text.
        assert_eq!(narrowest_column_type(&["1", "", "3"]), ColumnType::Int64);
        assert_eq!(narrowest_column_type(&["", "", ""]), ColumnType::String);
    }

    #[test]
    fn integers_past_the_signed_range_earn_an_unsigned_column_not_a_double() {
        // A double would spell the last of these 18446744073709552000, so
        // falling through to one is a rounded value rather than a wider column.
        assert_eq!(
            narrowest_column_type(&["1", "18446744073709551615"]),
            ColumnType::UInt64
        );

        // Signed still wins where it fits, so nothing that infers today moves.
        assert_eq!(narrowest_column_type(&["1", "-1"]), ColumnType::Int64);

        // No column holds both ends, so a mix of the two is a double after all.
        assert_eq!(
            narrowest_column_type(&["-1", "18446744073709551615"]),
            ColumnType::Double
        );
    }

    #[test]
    fn the_compression_names_are_the_ones_the_flag_documents() {
        assert_eq!(parse_compression("snappy"), Some(Compression::Snappy));
        assert_eq!(parse_compression("zstd"), Some(Compression::Zstd));
        assert_eq!(parse_compression("none"), Some(Compression::None));
        assert_eq!(parse_compression("uncompressed"), Some(Compression::None));
        assert_eq!(parse_compression("gzip"), None);
        assert_eq!(parse_compression("Snappy"), None);
    }
}
