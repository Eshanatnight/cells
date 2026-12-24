//! What a cell is, how wide it draws, and how a number reads back.

/// What a cell looks like to a reader, decided from its own text.
///
/// Read per cell rather than per column, because a column letter spans the
/// whole file and a file is a stack of unrelated tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellType {
    Empty,
    Number,
    Path,
    Text,
}

impl CellType {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Number => "number",
            Self::Path => "path",
            Self::Text => "text",
        }
    }
}

/// The bytes C's `isspace` calls space, which is what the C++ trimmed on.
///
/// Not `char::is_whitespace`, which would take non-breaking spaces with it, and
/// not `is_ascii_whitespace`, which leaves out the vertical tab.
const fn is_space_byte(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{b}' | '\u{c}')
}

pub fn trim_ascii(text: &str) -> &str {
    text.trim_matches(is_space_byte)
}

/// Parses a cell that is entirely a number.
///
/// Accepts surrounding whitespace, a leading sign, an exponent, and a trailing
/// `%` (uProf writes ratios that way).
pub fn parse_number(cell: &str) -> Option<f64> {
    let trimmed = trim_ascii(cell);
    let without_percent =
        trimmed.strip_suffix('%').map_or(trimmed, |body| trim_ascii(body));
    if without_percent.is_empty() {
        return None;
    }

    let negative = without_percent.starts_with('-');
    let digits = without_percent.strip_prefix(['+', '-']).unwrap_or(without_percent);

    // `parse` also accepts "inf" and "nan"; requiring a leading digit keeps
    // words out of the number bucket.
    if !digits.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<f64>().ok().map(|value| if negative { -value } else { value })
}

/// Requires a path-like prefix and no whitespace anywhere.
///
/// The whitespace rule is what keeps indented source-code cells such as
/// `        /* comment */` out of the path bucket.
pub fn looks_like_path(cell: &str) -> bool {
    if cell.is_empty() || cell.contains(is_space_byte) {
        return false;
    }
    if cell.starts_with('/')
        || cell.starts_with("~/")
        || cell.starts_with("./")
        || cell.starts_with("../")
    {
        return true;
    }
    let mut chars = cell.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(drive), Some(':'), Some('/' | '\\')) if drive.is_ascii_alphabetic()
    )
}

pub fn classify_cell(cell: &str) -> CellType {
    if cell.is_empty() {
        CellType::Empty
    } else if parse_number(cell).is_some() {
        CellType::Number
    } else if looks_like_path(cell) {
        CellType::Path
    } else {
        CellType::Text
    }
}

/// Number of codepoints, used as the on-screen width.
///
/// uProf output is ASCII, so this is exact there and a close approximation
/// elsewhere.
pub fn display_width(text: &str) -> usize {
    text.chars().count()
}

/// Truncates to `width` codepoints, ending with an ellipsis when text is cut.
pub fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_owned();
    }
    let kept: String = text.chars().take(width - 1).collect();
    format!("{kept}\u{2026}")
}

/// Pads to exactly `width` codepoints, truncating when too long.
///
/// Done by codepoint rather than with the formatter's own width, which counts
/// bytes.
pub fn fit_left(text: &str, width: usize) -> String {
    let body = truncate(text, width);
    let padding = width.saturating_sub(display_width(&body));
    body + &" ".repeat(padding)
}

pub fn fit_right(text: &str, width: usize) -> String {
    let body = truncate(text, width);
    let padding = width.saturating_sub(display_width(&body));
    " ".repeat(padding) + &body
}

/// Excel-style column label for a 0-based index: A, B, ... Z, AA, AB, ...
pub fn column_label(index: usize) -> String {
    let mut label = String::new();
    let mut n = index + 1;
    while n > 0 {
        let letter = u8::try_from((n - 1) % 26).unwrap_or(0) + b'A';
        label.insert(0, char::from(letter));
        n = (n - 1) / 26;
    }
    label
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellAddress {
    pub col: usize,
    pub row: usize,
}

pub fn parse_address(address: &str) -> Option<CellAddress> {
    let text = trim_ascii(address);
    let letters: String = text.chars().take_while(char::is_ascii_alphabetic).collect();
    let digits = text.get(letters.len()..)?;
    if letters.is_empty() || digits.is_empty() {
        return None;
    }

    let column = letters.chars().try_fold(0usize, |acc, letter| {
        let rank = usize::from(letter.to_ascii_uppercase() as u8 - b'A') + 1;
        acc.checked_mul(26)?.checked_add(rank)
    })?;
    let line = digits.parse::<usize>().ok()?;
    if line == 0 {
        return None;
    }
    Some(CellAddress { col: column - 1, row: line - 1 })
}

pub fn format_address(address: CellAddress) -> String {
    format!("{}{}", column_label(address.col), address.row + 1)
}

/// Case-insensitive substring test.
pub fn contains_fold(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    let pin = needle.as_bytes();
    if pin.len() > hay.len() {
        return false;
    }
    hay.windows(pin.len())
        .any(|window| window.iter().zip(pin).all(|(a, b)| a.eq_ignore_ascii_case(b)))
}

/// "6.6 KB", "1.3 MB". Used in the title bar and the dump header.
pub fn format_byte_size(bytes: usize) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    // A file large enough to lose f64 precision here is nine petabytes, and the
    // load path refuses anything past two gigabytes.
    #[allow(clippy::cast_precision_loss, reason = "bounded by MAX_DOCUMENT_BYTES")]
    let mut scaled = bytes as f64;
    let mut unit = 0usize;
    while scaled >= 1024.0 && unit + 1 < UNITS.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    match UNITS.get(unit) {
        Some(&name) if unit > 0 => format!("{scaled:.1} {name}"),
        _ => format!("{bytes} B"),
    }
}

/// Trims a trailing zero-run and a bare decimal point.
///
/// So 10.8200 reads as 10.82 in narrow columns without losing significant
/// digits.
pub fn trim_trailing_zeros(number: &str) -> String {
    if !number.contains('.') {
        return number.to_owned();
    }
    number.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Digits written after the decimal point, which is the scale the file chose.
///
/// An exponent moves the point, so digits behind one say nothing about scale
/// and count as none.
pub fn decimal_places(number: &str) -> usize {
    let trimmed = trim_ascii(number);
    let without_percent =
        trimmed.strip_suffix('%').map_or(trimmed, |body| trim_ascii(body));
    let mantissa = without_percent
        .split_once(['e', 'E'])
        .map_or(without_percent, |(head, _)| head);
    mantissa
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.chars().take_while(char::is_ascii_digit).count())
}

/// A total is exact at the scale of the values it came from, so it prints there.
pub fn format_fixed(value: f64, decimals: usize) -> String {
    trim_trailing_zeros(&format!("{value:.decimals$}"))
}

/// An average carries more precision than any of its inputs, so it prints to a
/// fixed number of significant figures instead.
///
/// Rust has no `%g`, so this is the C rule spelled out: fixed notation when the
/// exponent sits in `-4..digits`, scientific outside it, trailing zeros dropped
/// either way. The exponent that decides is the one the value has *after*
/// rounding, which is exactly what formatting in scientific notation at that
/// precision reports.
pub fn format_significant(value: f64, digits: i32) -> String {
    let precision = digits.max(1);
    let figures = usize::try_from(precision - 1).unwrap_or(0);
    let scientific = format!("{value:.figures$e}");
    let Some((mantissa, exponent_text)) = scientific.rsplit_once('e') else {
        return trim_trailing_zeros(&scientific);
    };
    let exponent = exponent_text.parse::<i32>().unwrap_or(0);

    if exponent < -4 || exponent >= precision {
        let sign = if exponent < 0 { '-' } else { '+' };
        let magnitude = exponent.unsigned_abs();
        return format!("{}e{sign}{magnitude:02}", trim_trailing_zeros(mantissa));
    }

    let places = usize::try_from(precision - 1 - exponent).unwrap_or(0);
    trim_trailing_zeros(&format!("{value:.places$}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_cell_numbers_parse_partial_ones_do_not() {
        assert_eq!(parse_number("10.8200"), Some(10.82));
        assert_eq!(parse_number("  25.67  "), Some(25.67));
        assert_eq!(parse_number("-0.5"), Some(-0.5));
        assert_eq!(parse_number("+3"), Some(3.0));
        assert_eq!(parse_number("1e3"), Some(1000.0));
        assert_eq!(parse_number("68.595%"), Some(68.595));
        assert_eq!(parse_number("708524"), Some(708_524.0));

        assert_eq!(parse_number("6.0.968.0 (INTERNAL)"), None);
        assert_eq!(parse_number("26.657 seconds"), None);
        assert_eq!(parse_number(""), None);
        assert_eq!(parse_number("nan"), None);
        assert_eq!(parse_number("inf"), None);
        assert_eq!(parse_number("CPU_TIME"), None);
        assert_eq!(parse_number("-"), None);
    }

    #[test]
    fn paths_need_a_path_prefix_and_no_whitespace() {
        assert!(looks_like_path("/home/eshan/apps/scimark2_64static"));
        assert!(looks_like_path("./relative"));
        assert!(looks_like_path("../up"));
        assert!(looks_like_path("~/home"));
        assert!(looks_like_path("C:/windows"));

        // The reason whitespace disqualifies a cell: indented source code would
        // otherwise read as a path and be coloured like one.
        assert!(!looks_like_path("        /* find pivot in column j */"));
        assert!(!looks_like_path("a/b"));
        assert!(!looks_like_path(""));
        assert!(!looks_like_path("1/2"));
    }

    #[test]
    fn cells_classify_by_content() {
        assert_eq!(classify_cell(""), CellType::Empty);
        assert_eq!(classify_cell("10.82"), CellType::Number);
        assert_eq!(classify_cell("/usr/bin/ls"), CellType::Path);
        assert_eq!(classify_cell("LU_factor"), CellType::Text);
        assert_eq!(classify_cell("            {"), CellType::Text);
    }

    #[test]
    fn column_labels_count_like_a_spreadsheet() {
        assert_eq!(column_label(0), "A");
        assert_eq!(column_label(25), "Z");
        assert_eq!(column_label(26), "AA");
        assert_eq!(column_label(51), "AZ");
        assert_eq!(column_label(52), "BA");
        assert_eq!(column_label(512), "SS");
    }

    #[test]
    fn addresses_round_trip() {
        for col in [0usize, 25, 26, 512] {
            for row in [0usize, 9, 511] {
                let address = CellAddress { col, row };
                let parsed = parse_address(&format_address(address));
                assert_eq!(parsed, Some(address));
            }
        }
    }

    #[test]
    fn malformed_addresses_are_rejected() {
        assert!(parse_address("c4").is_some(), "case-insensitive");
        assert!(parse_address("4C").is_none());
        assert!(parse_address("C").is_none());
        assert!(parse_address("4").is_none());
        assert!(parse_address("C0").is_none());
        assert!(parse_address("C4x").is_none());
        assert!(parse_address("").is_none());
    }

    #[test]
    fn widths_and_truncation_count_codepoints() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("\u{b7}\u{25b2}"), 2);
        assert_eq!(truncate("abcdef", 4), "abc\u{2026}");
        assert_eq!(truncate("abc", 4), "abc");
        assert_eq!(display_width(&truncate("abcdef", 4)), 4);
        assert_eq!(fit_left("ab", 5), "ab   ");
        assert_eq!(fit_right("ab", 5), "   ab");
        assert_eq!(display_width(&fit_left("abcdefgh", 5)), 5);
    }

    #[test]
    fn byte_sizes_read_the_way_a_title_bar_wants() {
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(6786), "6.6 KB");
        assert_eq!(format_byte_size(138_134), "134.9 KB");
    }

    #[test]
    fn decimal_places_are_counted_as_the_file_wrote_them() {
        assert_eq!(decimal_places("10.8200"), 4);
        assert_eq!(decimal_places("0.1"), 1);
        assert_eq!(decimal_places("708524"), 0);
        assert_eq!(decimal_places(" 26.657 "), 3);
        assert_eq!(decimal_places("45.50%"), 2);
        // An exponent moves the point, so the digits behind it say nothing
        // about the scale the value was written at.
        assert_eq!(decimal_places("1.5e-3"), 1);
        assert_eq!(decimal_places("not a number"), 0);
    }

    #[test]
    fn a_total_prints_at_its_inputs_scale_an_average_beyond_it() {
        // A total is exact where its inputs were, so the floating-point
        // remainder of adding them up never reaches the page. The nearest f64
        // to 51.3 *is* 51.299999999999997, which is what a summed column holds
        // and what printing it without a scale would show.
        assert_eq!(format_fixed(51.3, 4), "51.3");
        assert_eq!(format_fixed(0.01, 4), "0.01");
        assert_eq!(format_fixed(4032.0, 0), "4032");

        // An average is derived and carries more precision than any input, so
        // it is shown to significant figures rather than rounded to their scale.
        assert_eq!(format_significant(79.058_823_529_411_77, 6), "79.0588");
        assert_eq!(format_significant(0.855, 6), "0.855");
        assert_eq!(format_significant(708_524.0, 6), "708524");
    }

    #[test]
    fn trailing_zeros_are_dropped_without_losing_digits() {
        assert_eq!(trim_trailing_zeros("10.8200"), "10.82");
        assert_eq!(trim_trailing_zeros("25.0000"), "25");
        assert_eq!(trim_trailing_zeros("708524"), "708524");
        assert_eq!(trim_trailing_zeros("0.0100"), "0.01");
    }
}
